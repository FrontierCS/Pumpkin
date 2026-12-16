use std::io::Write as _;
use std::os::unix::net::UnixListener;
use std::sync::mpsc;
use std::time::Duration;
use std::{fs, thread};

use provider::operation::{
    Active, Completion, Input, Operation, Pending, Plan, Prepare, Request, Socket, Source, Step,
    Time,
};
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

#[test]
fn the_owner_polls_during_provider_io_at_startup_and_cleanup() {
    super::exercise(Scenario::LocalIo);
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

struct Delayed<'p, J> {
    stage: Stage<'p>,
    job: J,
}

enum Stage<'p> {
    Start(&'p Cloud),
    Connecting(&'p Cloud, UnixListener),
    Reading(thread::JoinHandle<()>),
    Removing,
    Done,
}

impl<T, J: Operation<T>> Operation<T> for Delayed<'_, J> {
    fn step(&mut self, input: Input) -> Step<'_, T> {
        match std::mem::replace(&mut self.stage, Stage::Done) {
            Stage::Start(cloud) => {
                let socket = cloud.record.join("provider.sock");
                self.stage = Stage::Connecting(cloud, UnixListener::bind(&socket).unwrap());
                Step::Io(Request::Connect(socket))
            }
            Stage::Connecting(cloud, listener) => {
                let Input::Complete(_, Completion::Connected(Ok(Socket::Unix(_)))) = input else {
                    panic!("the provider socket never connected");
                };
                listener.set_nonblocking(true).unwrap();
                listener.accept().unwrap();
                let socket = cloud.record.join("provider.sock");
                let path = cloud.record.join("probe");
                rustix::fs::mkfifoat(rustix::fs::CWD, &path, rustix::fs::Mode::RWXU).unwrap();
                let waiting = cloud.disk.waiting.clone();
                let fifo = path.clone();
                self.stage = Stage::Reading(thread::spawn(move || {
                    let mut writer = fs::File::options().write(true).open(&fifo).unwrap();
                    fs::remove_file(socket).unwrap();
                    // The reader has entered the worker. Hold it until the owner polls again.
                    let (resume, tick) = mpsc::channel();
                    *waiting.lock().unwrap() = Some(resume);
                    tick.recv_timeout(Duration::from_secs(2)).unwrap();
                    writer.write_all(b"ok").unwrap();
                }));
                Step::Io(Request::Tail { path, bytes: 2 })
            }
            Stage::Reading(writer) => {
                writer.join().unwrap();
                let Input::Complete(_, Completion::Read(path, bytes)) = input else {
                    panic!("the provider read never completed");
                };
                assert_eq!(bytes.unwrap(), b"ok");
                self.stage = Stage::Removing;
                Step::Io(Request::Unlink(path))
            }
            Stage::Removing => {
                let Input::Complete(now, Completion::Unlinked(path, Ok(()))) = input else {
                    panic!("the provider file was not removed");
                };
                assert!(!path.exists());
                self.job.step(Input::Advance(now))
            }
            Stage::Done => self.job.step(input),
        }
    }
}

fn ready<'p, T>(cloud: &'p Cloud, job: impl Operation<T> + 'p) -> Pending<'p, T> {
    let operation: Box<dyn Operation<T> + 'p> = if cloud.scenario == Scenario::LocalIo {
        Box::new(Delayed {
            stage: Stage::Start(cloud),
            job,
        })
    } else {
        Box::new(job)
    };
    Pending::ready(Active {
        source: Source::Simulated(Box::new(|_| provider::operation::SocketTurn {
            ready: true,
            transferred: 0,
        })),
        operation,
    })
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
        Ok(ready(self.0, Start(false)))
    }

    fn inventory(&self, _: &RunTag, _: Duration) -> Result<Pending<'p, Vec<SandboxId>>, String> {
        assert!(
            self.0
                .completed
                .borrow_mut()
                .insert(Name::from_static("inventory"))
        );
        Ok(ready(self.0, Listing))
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
