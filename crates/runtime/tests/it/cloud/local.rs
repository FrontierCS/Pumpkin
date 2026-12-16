use std::time::Duration;

use provider::operation::{Input, Operation, Pending, Plan, Prepare, Source, Step, Time};
use provider::{Checkpoint, Console, Create, Created, ImageRef, Role, RunTag, SandboxId};
use schema::ir::Name;
use schema::sandbox::SocketDial;
use serde_json::Value;

use super::{Cloud, RUN, Scenario};

const ID: &str = "id-agent-0";

#[test]
fn an_immediate_local_failure_records_the_attempt_before_shutdown() {
    super::exercise(Scenario::LocalDelete);
}

pub(super) fn check(cloud: Cloud) {
    assert_eq!(
        *cloud.completed.borrow(),
        [Name::from_static("inventory")].into()
    );
    let file = std::fs::File::open(cloud.record.join(ownership::FILE)).unwrap();
    let snapshot = ownership::Snapshot::read(RUN, file).unwrap();
    assert_eq!(snapshot.slots.len(), 1);
    assert!(
        matches!(&snapshot.slots["agents/first"], ownership::Receipt::Created {
        provider, id, delete: Some(ownership::Deletion::Failed)
    } if provider.as_str() == "cloud" && id == ID)
    );
    super::check_manual(cloud, ID);
}

struct Local<'a>(&'a Cloud);

impl Prepare for Cloud {
    fn prepare<'p>(
        &'p self,
        _: &RunTag,
        _: &Role,
        _: &ImageRef,
    ) -> Result<Box<dyn Plan<'p> + 'p>, String> {
        Ok(Box::new(Local(self)))
    }
}

struct Start(bool);

impl Operation<Created> for Start {
    fn step(&mut self, _: Input) -> Step<'_, Created> {
        if self.0 {
            return Step::Done(Err("failed startup".into()));
        }
        self.0 = true;
        Step::Checkpoint(Checkpoint::Allocated(ID.to_owned().into()))
    }
}

struct Listing;

impl Operation<Vec<SandboxId>> for Listing {
    fn step(&mut self, _: Input) -> Step<'_, Vec<SandboxId>> {
        Step::Done(Ok(vec![ID.to_owned().into()]))
    }
}

fn ready<'p, T>(job: impl Operation<T> + 'p) -> Pending<'p, T> {
    Pending {
        source: Source::Simulated(Box::new(|_| provider::operation::SocketTurn {
            ready: true,
            transferred: 0,
        })),
        operation: Box::new(job),
    }
}

impl<'p> Plan<'p> for Local<'p> {
    fn create(
        &self,
        request: &Create,
        _: SocketDial,
        _: Time,
    ) -> Result<Pending<'p, Created>, String> {
        if request.name != Name::from_static("agent-0") {
            return Err("only the first agent starts".into());
        }
        Ok(ready(Start(false)))
    }

    fn inventory(&self, _: &RunTag, _: Duration) -> Result<Pending<'p, Vec<SandboxId>>, String> {
        assert!(
            self.0
                .completed
                .borrow_mut()
                .insert(Name::from_static("inventory"))
        );
        Ok(ready(Listing))
    }

    fn confirm(
        &self,
        _: &RunTag,
        _: &SandboxId,
        _: &Value,
        _: Duration,
    ) -> Result<Pending<'p, ()>, String> {
        unreachable!("the launch already assigned an ID")
    }

    fn console(
        &self,
        _: &RunTag,
        _: &SandboxId,
        _: Duration,
    ) -> Result<Pending<'p, Console>, String> {
        Err("no console".into())
    }

    fn ended(&self, _: &SandboxId, _: Time) -> Result<Pending<'p, bool>, String> {
        unreachable!("the launch failed before admission")
    }

    fn delete(&self, _: &RunTag, id: &SandboxId, _: Duration) -> Result<Pending<'p, ()>, String> {
        assert_eq!(id.as_str(), ID);
        assert!(!self.0.failed.replace(true), "repeated local deletion");
        Err("daemon offline".into())
    }
}
