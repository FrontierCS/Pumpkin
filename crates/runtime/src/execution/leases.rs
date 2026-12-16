//! A lease becomes usable after setup and holds its instance until deletion is confirmed.

use std::collections::VecDeque;
use std::mem;
use std::ops::Range;
use std::time::Duration;

use decision::{Caller, Event, LeaseId};
use schema::ir::{Argv, Container, Name};
use schema::sandbox::op::{CommandEnd, OUTPUT_TAIL_BYTES, output_tail};
use schema::sandbox::{Entry, Launch, RelativePath, Root, command_env, dir_mode, pumpkin_dir};
use schema::workflow::{ContainerId, SessionId};

use super::shared::Confirmation;
use super::{Command, Incoming, Io, Owner, Part, Reply, Stage, Which, command_dir, target};
use crate::log;

pub(super) struct Lease {
    members: Range<u64>,
    waiting: usize,
    met: Vec<(Duration, u64, Container)>,
    live: usize,
    pub(super) collect: Duration,
    start: Duration,
    end: End,
}

enum End {
    Open,
    Closing,
    Failed(String),
}

impl Lease {
    pub(super) fn open(&self) -> bool {
        matches!(self.end, End::Open)
    }

    pub(super) fn slot_for(&self, container: ContainerId) -> u64 {
        self.members.start
            + match container {
                ContainerId::Main => 0,
                ContainerId::Companion(id) => 1 + id.index() as u64,
            }
    }

    pub(super) fn admit_companion(&mut self) {
        self.live += 1;
    }

    pub(super) fn met(
        &mut self,
        id: u64,
        container: &Container,
        sandbox: Name,
        at: Duration,
        entries: &mut Vec<log::Entry>,
    ) {
        assert!(self.members.contains(&id));
        if self.live > 1 {
            self.met.push((at, id, container.clone()));
            if self.met.len() != self.live {
                return;
            }
            self.record_members(&sandbox, entries);
        }
        entries.push(log::Entry::Met { sandbox, at });
    }

    fn record_members(&mut self, sandbox: &Name, entries: &mut Vec<log::Entry>) {
        self.met.sort_unstable_by_key(|(at, id, _)| (*at, *id));
        entries.extend(
            self.met
                .drain(..)
                .map(|(at, _, container)| log::Entry::ContainerMet {
                    sandbox: sandbox.clone(),
                    container,
                    at,
                }),
        );
    }

    pub(super) fn prepared(&mut self) -> bool {
        assert!(self.waiting > 0);
        self.waiting -= 1;
        self.waiting == 0
    }

    pub(super) fn closed(&mut self) -> Option<u64> {
        assert!(self.live > 0);
        self.live -= 1;
        (self.live == 0).then_some(self.members.start)
    }

    pub(super) fn fail(&mut self, reason: String) {
        if !matches!(self.end, End::Failed(_)) {
            self.end = End::Failed(reason);
        }
    }
}

pub(super) enum Runner {
    Idle,
    Directory(Run, Launch, Option<Duration>),
    Starting(Run, Option<Duration>),
    Running(Run),
    Killing(Run, Confirmation),
    Logs(Run, CommandEnd, Logs),
}

pub(super) struct Run {
    number: u64,
    required: bool,
}

enum Next {
    Wait,
    Send(Command),
    Running(Option<Duration>),
    Report(Event),
}

impl Runner {
    // While a put, start, kill or collect awaits its reply the channel cannot carry Freeze.
    fn pending(&self) -> bool {
        !matches!(
            self,
            Self::Idle | Self::Running(_) | Self::Killing(_, Confirmation::Exit)
        )
    }

    pub(super) fn interrupted(&self) -> Option<super::Collection> {
        match self {
            Self::Running(run) | Self::Killing(run, _) => {
                Some(target::output(None, run.number, false))
            }
            _ => None,
        }
    }

    fn collect(&mut self, run: Run, end: CommandEnd) -> Next {
        let output = target::output(None, run.number, false);
        *self = Self::Logs(run, end, Logs::default());
        Next::Send(Command::Collect(output))
    }

    fn replied(
        &mut self,
        lease: LeaseId,
        reply: Reply,
        closing: bool,
        notes: &mut Vec<log::Entry>,
    ) -> Result<Next, String> {
        let next = match (mem::replace(self, Self::Idle), reply) {
            (Self::Directory(..), _) if closing => Next::Wait,
            (Self::Directory(run, launch, timeout), Reply::Done) => {
                *self = Self::Starting(run, timeout);
                Next::Send(Command::Start(launch))
            }
            (Self::Directory(run, ..), Reply::Failed(why)) => {
                let reason = format!("making {} failed: {why}", command_dir(run.number));
                run.unstarted(lease, &reason)
            }
            (Self::Starting(run, timeout), Reply::Done) => {
                *self = Self::Running(run);
                Next::Running(timeout)
            }
            (Self::Starting(run, _), Reply::Failed(why)) => {
                run.unstarted(lease, &format!("the command didn't start: {why}"))
            }
            (Self::Running(run), Reply::Exited(status)) => {
                self.collect(run, CommandEnd::Exited(status))
            }
            (Self::Killing(run, mut wait), reply) => match wait.replied(reply) {
                Ok(None) => {
                    *self = Self::Killing(run, wait);
                    Next::Wait
                }
                Ok(Some(_)) => self.collect(run, CommandEnd::TimedOut),
                Err(why) => {
                    let why = format!("command {} wasn't killed: {why}", run.number);
                    if run.required {
                        *self = Self::Running(run);
                        return Err(why);
                    }
                    notes.push(log::Entry::Note(why));
                    if let Confirmation::Acknowledgement(status) = wait {
                        self.collect(run, CommandEnd::Exited(status))
                    } else {
                        *self = Self::Running(run);
                        Next::Running(None)
                    }
                }
            },
            (Self::Logs(run, end, mut logs), reply) => {
                if let Reply::Failed(why) = reply {
                    run.incomplete(
                        format!("command {}'s output is incomplete: {why}", run.number),
                        notes,
                    )?;
                }
                Next::Report(Event::CommandEnded {
                    lease,
                    command: run.number,
                    end,
                    stdout: run.tail(&mut logs.stdout, "command.stdout")?,
                    stderr: run.tail(&mut logs.stderr, "command.stderr")?,
                })
            }
            _ => return Err("unexpected runner reply".into()),
        };
        Ok(next)
    }
}

impl Run {
    fn unstarted(&self, lease: LeaseId, reason: &str) -> Next {
        Next::Report(Event::CommandEnded {
            lease,
            command: self.number,
            end: CommandEnd::Unstarted,
            stdout: String::new(),
            stderr: output_tail(reason.as_bytes()),
        })
    }

    fn incomplete(&self, reason: String, notes: &mut Vec<log::Entry>) -> Result<(), String> {
        if self.required {
            return Err(reason);
        }
        notes.push(log::Entry::Note(reason));
        Ok(())
    }

    fn tail(&self, bytes: &mut Option<VecDeque<u8>>, name: &str) -> Result<String, String> {
        match bytes {
            Some(bytes) => Ok(output_tail(bytes.make_contiguous())),
            None if self.required => Err(format!("command {}'s {name} is missing", self.number)),
            None => Ok(String::new()),
        }
    }
}

// Collect the complete tree to the record, retaining only the status reply's bounded suffixes.
#[derive(Default)]
pub(super) struct Logs {
    stdout: Option<VecDeque<u8>>,
    stderr: Option<VecDeque<u8>>,
    current: Option<Output>,
}

enum Output {
    Stdout,
    Stderr,
}

impl Logs {
    pub(super) fn entry(&mut self, entry: &Entry) {
        self.current = match entry {
            Entry::File { path, .. } if path.as_str() == "command.stdout" => {
                self.stdout = Some(VecDeque::new());
                Some(Output::Stdout)
            }
            Entry::File { path, .. } if path.as_str() == "command.stderr" => {
                self.stderr = Some(VecDeque::new());
                Some(Output::Stderr)
            }
            _ => None,
        };
    }

    pub(super) fn data(&mut self, bytes: &[u8]) {
        let tail = match self.current {
            Some(Output::Stdout) => self.stdout.as_mut(),
            Some(Output::Stderr) => self.stderr.as_mut(),
            None => None,
        };
        if let Some(tail) = tail {
            let bytes = &bytes[bytes.len().saturating_sub(OUTPUT_TAIL_BYTES)..];
            tail.drain(..(tail.len() + bytes.len()).saturating_sub(OUTPUT_TAIL_BYTES));
            tail.extend(bytes);
        }
    }
}

impl Owner<'_> {
    pub(super) fn start_lease(
        &mut self,
        io: &mut dyn Io,
        lease: LeaseId,
        (holder, grant): (Caller, SessionId),
        instance: u32,
        start_by: Duration,
        life: Duration,
    ) -> Result<(), String> {
        let session = self.workflow().session(grant);
        let runner = session.runner;
        let (instance_of_holder, start, collect) = match holder {
            Caller::Agent(_) => (0, self.core.phase_due(), self.core.teardown_due()),
            Caller::Job(_) => {
                let Some(slot) = self.caller(holder).and_then(|id| self.slots.get(&id)) else {
                    self.events.push_back((
                        io.now(),
                        Incoming::Decision(Event::LeaseFailed {
                            lease,
                            reason: "the lease's holder has already stopped".into(),
                        }),
                    ));
                    return Ok(());
                };
                let instance = match slot.which {
                    Which::Call(_, _, instance) => instance,
                    Which::Shared(_) => 0,
                    _ => return Err("a runner's holder is not a target".into()),
                };
                let by = if slot.owner.is_none() {
                    self.core.hard_end()
                } else {
                    self.core.teardown_due()
                };
                (instance, by, by)
            }
        };
        let instance = self.workflow().capacity().session(grant)
            + instance_of_holder * session.instances.get()
            + instance;
        let startup = self.placed.startup(runner.role());
        let by = io.now().saturating_add(startup).min(start).min(start_by);
        let collect = by.saturating_add(life).saturating_add(startup).min(collect);
        let slot = self.create(io, Which::Lease(lease, runner, instance), by, collect, None)?;
        let count = 1 + self.workflow().companions(runner.role());
        super::register(
            &mut self.leases,
            lease,
            Lease {
                members: slot..self.next_id,
                waiting: count,
                met: Vec::new(),
                // Only the main slot exists until admission.
                live: 1,
                collect,
                start,
                end: End::Open,
            },
        );
        Ok(())
    }

    pub(super) fn run_command(
        &mut self,
        io: &mut dyn Io,
        lease: LeaseId,
        command: u64,
        container: ContainerId,
        argv: Argv,
        timeout: Option<Duration>,
    ) -> Result<(), String> {
        let Some(active) = self.leases.get(&lease) else {
            return Ok(());
        };
        let id = active.slot_for(container);
        let slot = self.slots.get_mut(&id).ok_or("missing runner sandbox")?;
        if !matches!(slot.stage, Stage::Lease(Runner::Idle)) {
            return Ok(());
        }
        let Which::Lease(_, runner, _) = slot.which else {
            return Err("a lease did not name a runner".into());
        };
        let runner = self.placed.workflow().runner(runner);
        let (cwd, env) = match container {
            ContainerId::Main => (&runner.cwd, &runner.env),
            ContainerId::Companion(id) => {
                let companion = runner.companion(id);
                (&companion.cwd, &companion.env)
            }
        };
        let dir = command_dir(command);
        let output = pumpkin_dir().join(&dir);
        let launch = Launch {
            argv,
            cwd: cwd.clone(),
            env: command_env(env),
            stdin: None,
            stdout: output.join(&const { RelativePath::from_static("command.stdout") }),
            stderr: output.join(&const { RelativePath::from_static("command.stderr") }),
        };
        let run = Run {
            number: command,
            required: self.waiters.contains_key(&lease),
        };
        slot.stage = Stage::Lease(Runner::Directory(run, launch, timeout));
        slot.by = active.start;
        let put = Command::Put {
            dir: pumpkin_dir(),
            root: Root::Kept,
            parts: vec![Part::Dir(dir, dir_mode())],
        };
        if let Err(why) = slot.send(&mut self.trees, put) {
            return self.disconnected(io, id, why);
        }
        slot.interest(io, id)
    }

    pub(super) fn lease_reply(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        reply: Reply,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("missing runner sandbox")?;
        let (Which::Lease(lease, ..), Stage::Lease(runner)) = (slot.which, &mut slot.stage) else {
            return Err("unexpected runner reply".into());
        };
        let active = &self.leases[&lease];
        let closing = !active.open();
        let next = match runner.replied(lease, reply, closing, &mut self.entries) {
            Ok(next) => next,
            Err(reason) => {
                let which = slot.which;
                self.failure(io, which, reason)?;
                return self.close_lease(io, lease);
            }
        };
        let retire = closing && !runner.pending();
        match next {
            Next::Send(command) => {
                if matches!(command, Command::Collect(_)) {
                    slot.by = active.collect;
                }
                if let Err(why) = slot.send(&mut self.trees, command) {
                    return self.disconnected(io, id, why);
                }
                slot.interest(io, id)?;
            }
            Next::Running(timeout) => {
                slot.by = timeout.map_or(self.core.hard_end(), |timeout| {
                    io.now().saturating_add(timeout)
                });
            }
            Next::Wait => {}
            Next::Report(event) => {
                slot.by = self.core.hard_end();
                self.events.push_back((io.now(), Incoming::Decision(event)));
            }
        }
        if retire {
            return self.retire(io, id, None);
        }
        Ok(())
    }

    pub(super) fn lease_due(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        lease: LeaseId,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("missing runner sandbox")?;
        let Stage::Lease(runner) = &mut slot.stage else {
            return Err("a command timeout requires a runner".into());
        };
        let Runner::Running(run) = mem::replace(runner, Runner::Idle) else {
            return self.disconnected(io, id, "the runner's session exceeded its deadline".into());
        };
        *runner = Runner::Killing(run, Confirmation::Both);
        slot.by = self.leases[&lease].start;
        if let Err(why) = slot.send(&mut self.trees, Command::Kill) {
            return self.disconnected(io, id, why);
        }
        slot.interest(io, id)
    }

    pub(super) fn close_lease(&mut self, io: &mut dyn Io, lease: LeaseId) -> Result<(), String> {
        self.trees.cancel_lease_log(lease);
        self.cut_transfer(io, lease)?;
        let Some(active) = self.leases.get_mut(&lease) else {
            return Ok(());
        };
        if active.open() {
            active.end = End::Closing;
        }
        let members = active.members.clone();
        let collect = active.collect;
        let which = self.slots[&members.start].which;
        active.record_members(&which.name(), &mut self.entries);
        for id in members {
            let Some(slot) = self.slots.get_mut(&id) else {
                // Until admission only the main slot exists.
                break;
            };
            if slot.session.unsent_start() {
                self.delete(io, id)?;
            } else if let Stage::Lease(runner) = &slot.stage
                && runner.pending()
            {
                slot.by = collect;
            } else {
                self.retire(io, id, None)?;
            }
        }
        Ok(())
    }

    pub(super) fn lease_ended(&mut self, lease: LeaseId) -> Result<Event, String> {
        let active = self.leases.remove(&lease).ok_or("unknown deleted lease")?;
        for id in active.members.skip(1) {
            self.slots.remove(&id);
        }
        match active.end {
            End::Closing => Ok(Event::LeaseEnded { lease }),
            End::Failed(reason) => Ok(Event::LeaseFailed { lease, reason }),
            End::Open => Err("a live runner was deleted before its lease closed".into()),
        }
    }
}
