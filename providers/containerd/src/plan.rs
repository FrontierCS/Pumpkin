//! Resolve the image and the role's reserved CPU shares once, before driving sessions.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use containerd::operation::{Containers, Operation as Rpc, QueryStep, Status, Step as Progress};
use jiff::Timestamp;
use provider::operation::{
    Active, Completion, Input, Operation, Peer, Pending, Plan, Prepare, Request, Socket, Source,
    Step, Time,
};
use provider::{Console, Create, Created, ImageRef, Role, RunTag, SandboxId};
use schema::ir::AbsolutePath;
use schema::sandbox::SocketDial;
use serde_json::Value;
use stdx::Context as _;

use super::{
    Prepared, RUN_LABEL, Simulated, checkpoint, console_log, created, creation, deleted, owned_log,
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

const CONSOLE_TAIL_LINES: usize = 20;
const CONSOLE_READ_CAP: u32 = 64 << 10;

trait Stream: Read + Write {}
impl<S: Read + Write> Stream for S {}

#[derive(Clone, Copy)]
pub(super) enum Service<'p> {
    #[cfg(all(target_os = "linux", feature = "live"))]
    Local {
        path: &'p Path,
        namespace: &'p str,
    },
    Simulated(&'p Simulated),
}

impl<'p> Service<'p> {
    fn open<T, O: Operation<T> + 'p>(
        self,
        start: impl FnOnce(Box<dyn Stream + 'p>, &str, Duration) -> Result<O, String> + 'p,
    ) -> Pending<'p, T> {
        match self {
            Self::Simulated(peer) => Pending::connect(
                Path::new("/containerd.sock"),
                Some(peer),
                move |socket, now| {
                    if !matches!(socket, Socket::Simulated) {
                        return Err("simulation requires a virtual provider socket".into());
                    }
                    let stream = peer.daemon.wire();
                    let readiness = stream.readiness();
                    let source = Source::Simulated(Box::new(move |interest| {
                        provider::operation::SocketTurn {
                            ready: readiness.ready(interest),
                            transferred: readiness.take_transferred(),
                        }
                    }));
                    let operation = start(Box::new(stream), containerd::DEFAULT_NAMESPACE, now)?;
                    Ok(Active {
                        source,
                        operation: Box::new(operation),
                    })
                },
            ),
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Local { path, namespace } => Pending::connect(path, None, move |socket, now| {
                let Socket::Unix(stream) = socket else {
                    return Err("containerd requires a Unix socket".into());
                };
                let handle = stream
                    .try_clone()
                    .context("watching the containerd socket")?;
                let operation = start(Box::new(stream), namespace, now)?;
                Ok(Active {
                    source: Source::Socket(std::rc::Rc::new(handle)),
                    operation: Box::new(operation),
                })
            }),
        }
    }
}

impl Peer for Simulated {
    fn execute(&self, request: Request) -> Completion {
        match request {
            Request::Connect(_) => Completion::Connected(Ok(Socket::Simulated)),
            // The virtual daemon tracks log ownership but no command writes console bytes.
            Request::Tail { path, .. } => Completion::Read(path, Ok(Vec::new())),
            Request::Unlink(path) => {
                let result = self.daemon.unlink(&path).map_err(io::Error::other);
                Completion::Unlinked(path, result)
            }
        }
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
        let at = Timestamp::UNIX_EPOCH
            .saturating_add(time.unix.since_epoch())
            .unwrap_or(Timestamp::MAX);
        Ok(self.service.open(move |stream, namespace, now| {
            if now >= by {
                return Err("creating container timed out before starting".into());
            }
            let rpc = Rpc::create(stream, namespace, &config, RUN_LABEL, at, by)?;
            Ok(Launch {
                id: SandboxId::from(config.id),
                rpc,
            })
        }))
    }

    fn inventory(
        &self,
        run: &RunTag,
        now: Duration,
    ) -> Result<Pending<'p, Vec<SandboxId>>, String> {
        let filter = super::run_filter(run);
        Ok(self.service.open(move |stream, namespace, _| {
            let rpc = containerd::operation::Inventory::new(stream, namespace, &filter, now);
            Ok(Inventory(rpc))
        }))
    }

    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &Value,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String> {
        let at = creation(token)?;
        let run = run.clone();
        let id = id.clone();
        Ok(self.service.open(move |stream, namespace, _| {
            let rpc = Rpc::confirm(
                stream,
                namespace,
                id.as_str(),
                at,
                RUN_LABEL,
                run.as_str(),
                now,
            );
            Ok(Confirm(rpc))
        }))
    }

    fn console(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, Console>, String> {
        let run = run.clone();
        let id = id.clone();
        let logs = self.logs.clone();
        Ok(self.service.open(move |stream, namespace, _| {
            let rpc = Containers::new(stream, namespace, &super::run_filter(&run), now);
            Ok(ReadConsole { run, id, logs, rpc })
        }))
    }

    fn ended(&self, id: &SandboxId, time: Time) -> Result<Pending<'p, bool>, String> {
        let id = id.clone();
        Ok(self.service.open(move |stream, namespace, _| {
            let status = Status::new(stream, namespace, id.as_str(), time.by);
            Ok(Inspect(status))
        }))
    }

    fn delete(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String> {
        let run = run.clone();
        let id = id.clone();
        Ok(self.service.open(move |stream, namespace, _| {
            let rpc = Rpc::remove(stream, namespace, id.as_str(), now);
            Ok(Remove { run, id, rpc })
        }))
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
    logs: AbsolutePath,
    rpc: Containers<Box<dyn Stream + 'p>>,
}

impl Operation<Console> for ReadConsole<'_> {
    fn step(&mut self, input: Input) -> Step<'_, Console> {
        let now = match input {
            Input::Advance(now) => now,
            Input::Cancel(_) => return Step::Done(Err("the console read was cancelled".into())),
            Input::Complete(_, Completion::Read(path, bytes)) => {
                let bytes = missing(bytes).context(format_args!("reading {}", path.display()));
                return Step::Done(bytes.map(|bytes| console(&bytes)));
            }
            Input::Complete(..) => return Step::Done(Err("expected a console read".into())),
        };
        match self.rpc.step(now) {
            QueryStep::Again => Step::Again,
            QueryStep::Wait(interest, by) => Step::Wait(interest, by),
            QueryStep::Done(result) => match result
                .and_then(|entries| console_log(&self.run, &self.id, &entries, &self.logs))
            {
                Ok(path) => Step::Io(Request::Tail {
                    path,
                    bytes: CONSOLE_READ_CAP,
                }),
                Err(why) => Step::Done(Err(why)),
            },
        }
    }
}

fn missing<T: Default>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        result => result,
    }
}

fn console(bytes: &[u8]) -> Console {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(CONSOLE_TAIL_LINES);
    let mut text = lines[start..].join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    Console { text }
}

fn query<T, U>(progress: QueryStep<T>, finish: impl FnOnce(T) -> U) -> Step<'static, U> {
    match progress {
        QueryStep::Again => Step::Again,
        QueryStep::Wait(interest, by) => Step::Wait(interest, by),
        QueryStep::Done(result) => Step::Done(result.map(finish)),
    }
}

struct Inspect<'p>(Status<Box<dyn Stream + 'p>>);

impl Operation<bool> for Inspect<'_> {
    fn step(&mut self, input: Input) -> Step<'_, bool> {
        query(self.0.step(input.now()), |task| {
            task.is_none_or(|state| state == containerd::TaskState::Stopped)
        })
    }
}

struct Remove<'p> {
    run: RunTag,
    id: SandboxId,
    rpc: Rpc<Box<dyn Stream + 'p>>,
}

impl Operation<()> for Remove<'_> {
    fn step(&mut self, input: Input) -> Step<'_, ()> {
        let id = self.id.as_str();
        if let Input::Complete(_, reply) = input {
            let Completion::Unlinked(path, result) = reply else {
                return Step::Done(Err("expected a log removal".into()));
            };
            self.rpc.unlinked(missing(result).context(path.display()));
            return Step::Again;
        }
        match self.rpc.step(input.now()) {
            Progress::Again => Step::Again,
            Progress::Wait(interest, by) => Step::Wait(interest, by),
            Progress::Checkpoint(_) => unreachable!("only a create takes checkpoints"),
            Progress::Check(labels) => {
                let log = owned_log(&self.run, id, labels);
                self.rpc.checked(log);
                Step::Again
            }
            Progress::Unlink(log) => Step::Io(Request::Unlink(log.to_owned())),
            Progress::Done(result) => Step::Done(deleted(id, result)),
        }
    }
}

struct Inventory<'p>(containerd::operation::Inventory<Box<dyn Stream + 'p>>);
impl Operation<Vec<SandboxId>> for Inventory<'_> {
    fn step(&mut self, input: Input) -> Step<'_, Vec<SandboxId>> {
        query(self.0.step(input.now()), super::ids)
    }
}
