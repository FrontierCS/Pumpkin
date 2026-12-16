//! Commands describe effects at the simulated helper boundary. No service SDK or wire codec.

use std::time::Duration;

use provider::command::{
    self, Command, Job, List, Lookup, Operations, Output, Pending, Service, Step,
};
use provider::operation::Time;
use provider::{Console, Create, Created, ListenDials, Listened, RunTag, SandboxId, Undeleted};
use schema::ir::Name;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{Platform, Route};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub(super) run: String,
    pub(super) call: Call,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Call {
    Create {
        name: Name,
        role: Name,
        image: String,
        limits: schema::workflow::Resources,
        grant: String,
        hard_end: Duration,
    },
    Connect(String),
    Inventory,
    Locate(Name),
    Delete(String),
    WaitDeleted(String),
}

#[derive(Serialize, Deserialize)]
pub(super) enum Release {
    Accepted,
    Deleted,
    Unconfirmed,
    Missing,
}

fn send(run: &str, call: Call, by: Duration) -> Command {
    let request = Request {
        run: run.to_owned(),
        call,
    };
    Command {
        program: "simulated",
        arguments: Vec::new(),
        retain_env: &[],
        env: Vec::new(),
        input: Some(serde_json::to_vec(&request).unwrap()),
        by,
    }
}

fn read<T: DeserializeOwned>(output: Output) -> Result<T, String> {
    let bytes = output.map_err(|failure| failure.message)?;
    Ok(serde_json::from_slice(&bytes).unwrap())
}

impl Service<ListenDials, Listened> for Platform {
    fn operations(&self) -> &dyn Operations {
        self
    }

    fn start(
        &self,
        create: &Create,
        dial: ListenDials,
        time: Time,
    ) -> Result<Pending<'_, Result<Listened, String>>, String> {
        assert!(create.assets.is_empty() && dial.companions.is_empty());
        assert!(time.unix < create.by && create.by <= create.hard_end);
        let run = create.run.as_str().to_owned();
        let by = time.create_by(create);
        let call = Call::Create {
            name: create.name.clone(),
            role: create.role.name.clone(),
            image: create.image.as_str().to_owned(),
            limits: create.role.resources,
            grant: dial.main.grant.digits(),
            hard_end: create.hard_end.since_epoch(),
        };
        Ok(Box::new(Launch {
            run,
            by,
            phase: Phase::New(call),
        }))
    }
}

struct Launch {
    run: String,
    by: Duration,
    phase: Phase,
}

enum Phase {
    New(Call),
    Sent,
    Claimed(String),
    Connecting(String),
}

impl Job<Result<Listened, String>> for Launch {
    fn step(&mut self, _: Duration, output: Option<Output>) -> Step<Result<Listened, String>> {
        match std::mem::replace(&mut self.phase, Phase::Sent) {
            Phase::New(call) => Step::Run(send(&self.run, call, self.by)),
            Phase::Sent => match read::<String>(output.unwrap()) {
                Ok(id) => {
                    self.phase = Phase::Claimed(id.clone());
                    Step::Claim(id.into())
                }
                Err(why) => Step::Done(Err(why)),
            },
            Phase::Claimed(id) => {
                self.phase = Phase::Connecting(id.clone());
                Step::Setup(send(&self.run, Call::Connect(id), self.by))
            }
            Phase::Connecting(id) => {
                Step::Done(read::<Route>(output.unwrap()).map(|route| Listened {
                    created: Created {
                        id: id.into(),
                        phases: Vec::new(),
                    },
                    main: route.endpoint(),
                    relay: None,
                }))
            }
        }
    }
}

impl Operations for Platform {
    fn locate(&self, run: &RunTag, name: &Name) -> Pending<'_, Result<SandboxId, String>> {
        let run = run.as_str().to_owned();
        let name = name.clone();
        command::locate(
            TIMEOUT,
            format!("no match for {name}"),
            move |by| send(&run, Call::Locate(name.clone()), by),
            |output| match read::<Vec<String>>(output)?.as_slice() {
                [] => Ok(Lookup::RetryAfter(Duration::from_millis(10))),
                [id] => Ok(Lookup::Found(id.clone().into())),
                _ => Err("ambiguous launch".into()),
            },
        )
    }

    fn list(&self, run: &RunTag, which: List<'_>) -> Pending<'_, Result<Vec<SandboxId>, String>> {
        if matches!(which, List::Ended(_)) {
            return command::ready(Ok(Vec::new()));
        }
        let run = run.as_str().to_owned();
        command::call(
            TIMEOUT,
            move |by| send(&run, Call::Inventory, by),
            |output| {
                Ok(read::<Vec<String>>(output)?
                    .into_iter()
                    .map(SandboxId::from)
                    .collect())
            },
        )
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Pending<'_, Result<(), Undeleted>> {
        Box::new(Delete {
            run: run.as_str().to_owned(),
            remaining: ids.to_vec(),
            failed: Vec::new(),
            by: None,
        })
    }

    fn console(&self, _: &RunTag, _: &SandboxId) -> Pending<'_, Result<Console, String>> {
        command::ready(Ok(Console {
            text: String::new(),
        }))
    }
}

struct Delete {
    run: String,
    remaining: Vec<SandboxId>,
    failed: Vec<(SandboxId, String)>,
    by: Option<Duration>,
}

impl Job<Result<(), Undeleted>> for Delete {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<(), Undeleted>> {
        let by = *self.by.get_or_insert(now + TIMEOUT);
        if let Some(output) = output {
            let id = self.remaining.pop().unwrap();
            match read(output) {
                Ok(Release::Accepted) => {
                    let call = Call::WaitDeleted(id.as_str().to_owned());
                    self.remaining.push(id);
                    return Step::Run(send(&self.run, call, by));
                }
                Ok(Release::Deleted) => {}
                Ok(Release::Missing) => self
                    .failed
                    .push((id, "Runpod sandbox ID missing after termination".into())),
                Ok(Release::Unconfirmed) => self.failed.push((id, "deletion still pending".into())),
                Err(why) => self.failed.push((id, why)),
            }
        }
        match self.remaining.last() {
            Some(id) => Step::Run(send(&self.run, Call::Delete(id.as_str().to_owned()), by)),
            None => Step::Done(Undeleted::of(std::mem::take(&mut self.failed))),
        }
    }
}
