//! Resolve the image and the role's reserved CPU shares once, before driving sessions.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use containerd::operation::{Containers, Operation as Rpc, QueryStep, Status, Step as Progress};
use jiff::Timestamp;
use provider::operation::{Input, Operation, Pending, Plan, Prepare, Source, Step, Time};
use provider::{Console, Create, Created, ImageRef, Role, RunTag, SandboxId};
use schema::ir::AbsolutePath;
use schema::sandbox::SocketDial;
use serde_json::Value;

use super::{
    Prepared, RUN_LABEL, Simulated, checkpoint, console, created, creation, deleted, owned_log,
};

impl Prepare for Simulated {
    fn prepare<'p>(
        &'p self,
        run: &RunTag,
        role: &Role,
        image: &ImageRef,
    ) -> Result<Box<dyn Plan<'p> + 'p>, String> {
        Ok(Box::new(Prepared::simulated(self, run, role, image)?))
    }
}

pub(super) trait Stream: Read + Write {}
impl<S: Read + Write> Stream for S {}

pub(super) struct Connection<'p> {
    pub(super) namespace: &'p str,
    pub(super) source: Source,
    pub(super) stream: Box<dyn Stream + 'p>,
}

pub(super) trait Service {
    fn connect(&self) -> Result<Connection<'_>, String>;
    fn mount(&self, path: &Path, target: &str) -> Result<AbsolutePath, String>;
    fn unlink(&self, path: &Path) -> Result<(), String>;
    fn log(&self, id: &SandboxId, path: Option<PathBuf>) -> Result<String, String>;
}

impl Service for Simulated {
    fn connect(&self) -> Result<Connection<'_>, String> {
        let stream = self.daemon.wire();
        let readiness = stream.readiness();
        Ok(Connection {
            namespace: containerd::DEFAULT_NAMESPACE,
            source: Source::Simulated(Box::new(move |interest| provider::operation::SocketTurn {
                ready: readiness.ready(interest),
                transferred: readiness.take_transferred(),
            })),
            stream: Box::new(stream),
        })
    }

    fn mount(&self, path: &Path, _: &str) -> Result<AbsolutePath, String> {
        let path = Path::new("/").join(path);
        let path = path.to_str().ok_or("non-UTF-8 mount path")?;
        AbsolutePath::try_from(path.replace(std::path::MAIN_SEPARATOR, "/"))
    }

    fn unlink(&self, path: &Path) -> Result<(), String> {
        self.daemon.unlink(path)
    }

    fn log(&self, _: &SandboxId, _: Option<PathBuf>) -> Result<String, String> {
        // The virtual daemon tracks log ownership but no command writes console bytes.
        Ok(String::new())
    }
}

impl<'p> Plan<'p> for Prepared<'p> {
    fn create(
        &self,
        request: &Create,
        dial: SocketDial,
        time: Time,
    ) -> Result<Pending<'p, Created>, String> {
        let by = time.create_by(request);
        let timeout = by
            .checked_sub(time.now)
            .filter(|left| !left.is_zero())
            .ok_or("creating container timed out before starting")?;
        let config = self.config(request, &dial, timeout)?;
        let connection = self.service.connect()?;
        let at = Timestamp::UNIX_EPOCH
            .saturating_add(time.unix.since_epoch())
            .unwrap_or(Timestamp::MAX);
        let rpc = Rpc::create(
            connection.stream,
            connection.namespace,
            &config,
            RUN_LABEL,
            at,
            by,
        )?;
        Ok(Pending {
            source: connection.source,
            operation: Box::new(Launch {
                id: SandboxId::from(config.id),
                rpc,
            }),
        })
    }

    fn inventory(
        &self,
        run: &RunTag,
        now: Duration,
    ) -> Result<Pending<'p, Vec<SandboxId>>, String> {
        let connection = self.service.connect()?;
        let rpc = containerd::operation::Inventory::new(
            connection.stream,
            connection.namespace,
            &super::run_filter(run),
            now,
        );
        Ok(Pending {
            source: connection.source,
            operation: Box::new(Inventory(rpc)),
        })
    }

    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &Value,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String> {
        let at = creation(token)?;
        let connection = self.service.connect()?;
        let rpc = Rpc::confirm(
            connection.stream,
            connection.namespace,
            id.as_str(),
            at,
            RUN_LABEL,
            run.as_str(),
            now,
        );
        Ok(Pending {
            source: connection.source,
            operation: Box::new(Confirm(rpc)),
        })
    }

    fn console(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, Console>, String> {
        let connection = self.service.connect()?;
        let rpc = Containers::new(
            connection.stream,
            connection.namespace,
            &super::run_filter(run),
            now,
        );
        Ok(Pending {
            source: connection.source,
            operation: Box::new(ReadConsole {
                run: run.clone(),
                id: id.clone(),
                service: self.service,
                rpc,
            }),
        })
    }

    fn ended(&self, id: &SandboxId, time: Time) -> Result<Pending<'p, bool>, String> {
        let connection = self.service.connect()?;
        let status = Status::new(
            connection.stream,
            connection.namespace,
            id.as_str(),
            time.by,
        );
        Ok(Pending {
            source: connection.source,
            operation: Box::new(Inspect(status)),
        })
    }

    fn delete(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String> {
        let service = self.service;
        let connection = service.connect()?;
        let rpc = Rpc::remove(connection.stream, connection.namespace, id.as_str(), now);
        Ok(Pending {
            source: connection.source,
            operation: Box::new(Remove {
                run: run.clone(),
                id: id.clone(),
                service,
                rpc,
            }),
        })
    }
}

struct Launch<'p> {
    id: SandboxId,
    rpc: Rpc<Box<dyn Stream + 'p>>,
}

impl Operation<Created> for Launch<'_> {
    fn step(&mut self, input: Input) -> Step<'_, Created> {
        if let Input::Cancel(now) = input {
            self.rpc.cancel(now);
        }
        match self.rpc.step(input.now()) {
            Progress::Again => Step::Again,
            Progress::Wait(interest, by) => Step::Wait(interest, by),
            Progress::Checkpoint(at) => Step::Checkpoint(checkpoint(&self.id, at)),
            Progress::Done(result) => Step::Done(created(&self.id, result)),
            Progress::Check(_) | Progress::Unlink(_) => {
                unreachable!("only removal checks ownership and unlinks logs")
            }
        }
    }

    fn checkpoint_failed(&self, why: String) -> String {
        self.rpc.checkpoint_failed(why)
    }
}

struct Confirm<'p>(Rpc<Box<dyn Stream + 'p>>);

impl Operation<()> for Confirm<'_> {
    fn step(&mut self, input: Input) -> Step<'_, ()> {
        match self.0.step(input.now()) {
            Progress::Again => Step::Again,
            Progress::Wait(interest, by) => Step::Wait(interest, by),
            Progress::Done(result) => Step::Done(result),
            Progress::Check(_) | Progress::Unlink(_) | Progress::Checkpoint(_) => {
                unreachable!("confirmation needs no new checkpoint or deletion")
            }
        }
    }
}

struct ReadConsole<'p> {
    run: RunTag,
    id: SandboxId,
    service: &'p dyn Service,
    rpc: Containers<Box<dyn Stream + 'p>>,
}

impl Operation<Console> for ReadConsole<'_> {
    fn step(&mut self, input: Input) -> Step<'_, Console> {
        let Input::Advance(now) = input else {
            return Step::Done(Err("the console read was cancelled".into()));
        };
        query(self.rpc.step(now), |entries| {
            console(&self.run, &self.id, &entries, self.service)
        })
    }
}

fn query<T, U>(
    progress: QueryStep<T>,
    finish: impl FnOnce(T) -> Result<U, String>,
) -> Step<'static, U> {
    match progress {
        QueryStep::Again => Step::Again,
        QueryStep::Wait(interest, by) => Step::Wait(interest, by),
        QueryStep::Done(result) => Step::Done(result.and_then(finish)),
    }
}

struct Inspect<'p>(Status<Box<dyn Stream + 'p>>);

impl Operation<bool> for Inspect<'_> {
    fn step(&mut self, input: Input) -> Step<'_, bool> {
        query(self.0.step(input.now()), |task| {
            Ok(task.is_none_or(|state| state == containerd::TaskState::Stopped))
        })
    }
}

struct Remove<'p> {
    run: RunTag,
    id: SandboxId,
    service: &'p dyn Service,
    rpc: Rpc<Box<dyn Stream + 'p>>,
}

impl Operation<()> for Remove<'_> {
    fn step(&mut self, input: Input) -> Step<'_, ()> {
        let id = self.id.as_str();
        match self.rpc.step(input.now()) {
            Progress::Again => Step::Again,
            Progress::Wait(interest, by) => Step::Wait(interest, by),
            Progress::Checkpoint(_) => unreachable!("only a create takes checkpoints"),
            Progress::Check(labels) => {
                let log = owned_log(&self.run, id, labels);
                self.rpc.checked(log);
                Step::Again
            }
            Progress::Unlink(log) => {
                let result = self.service.unlink(log);
                self.rpc.unlinked(result);
                Step::Again
            }
            Progress::Done(result) => Step::Done(deleted(id, result)),
        }
    }
}

struct Inventory<'p>(containerd::operation::Inventory<Box<dyn Stream + 'p>>);
impl Operation<Vec<SandboxId>> for Inventory<'_> {
    fn step(&mut self, input: Input) -> Step<'_, Vec<SandboxId>> {
        query(self.0.step(input.now()), |ids| Ok(super::ids(ids)))
    }
}
