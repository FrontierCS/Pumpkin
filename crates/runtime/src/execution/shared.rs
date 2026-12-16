//! One work target can serve many jobs. The next job may start only after
//! the previous command has exited and its input has been removed.

use std::collections::{BTreeSet, VecDeque};
use std::mem;
use std::ops::ControlFlow;
use std::time::Duration;

use decision::{CallResult, Caller, Event, JobId};
use schema::sandbox::op::CommandEnd;
use schema::sandbox::{ExitStatus, Root};
use schema::workflow::{AgentId, TargetId};
use stdx::Context as _;

use super::target::{self, Outstanding};
use super::{
    Call, Command, Entry, Incoming, Io, Owner, Ready, Reply, Shutdown, Stage, Stopped, Targeted,
    Which, slots,
};
use crate::body::{Cut, Stdin};

pub(super) enum End {
    Returned(Result<CallResult, String>),
    Cut(Cut),
}

pub(super) struct Release {
    pub(super) job: JobId,
    end: End,
    stdin: Stdin,
    wait: Wait,
}

enum Wait {
    Client(Outstanding),
    Kill(u64, Confirmation),
    Logs(u64, CommandEnd),
    Clear,
}

pub(super) enum Confirmation {
    Both,
    Exit,
    Acknowledgement(ExitStatus),
}

impl Confirmation {
    pub(super) fn replied(&mut self, reply: Reply) -> Result<Option<ExitStatus>, String> {
        match (&*self, reply) {
            (Self::Both, Reply::Done) => *self = Self::Exit,
            (Self::Both, Reply::Exited(status)) => *self = Self::Acknowledgement(status),
            (Self::Exit, Reply::Exited(status)) => return Ok(Some(status)),
            (Self::Acknowledgement(status), Reply::Done) => return Ok(Some(*status)),
            (_, Reply::Failed(why)) => return Err(why),
            _ => return Err("unexpected reply to a kill request".into()),
        }
        Ok(None)
    }
}

enum Next {
    Wait,
    Send(Command),
    Done,
}

impl Release {
    fn step(
        &mut self,
        reply: Option<Reply>,
        entries: &mut VecDeque<(Duration, Incoming)>,
        at: Duration,
    ) -> Result<Next, String> {
        if let Some(reply) = reply {
            self.replied(reply, entries, at)?;
        }
        Ok(match self.wait {
            Wait::Client(Outstanding::Running(command)) => {
                self.wait = Wait::Kill(command, Confirmation::Both);
                Next::Send(Command::Kill)
            }
            Wait::Client(Outstanding::Idle) if matches!(self.stdin, Stdin::Staged) => {
                self.wait = Wait::Clear;
                Next::Send(Command::Put {
                    dir: Stdin::DIR,
                    root: Root::Replaced,
                    parts: Vec::new(),
                })
            }
            Wait::Client(Outstanding::Idle) => Next::Done,
            Wait::Logs(command, _) => Next::Send(Command::Collect(target::output(
                Some(self.job),
                command,
                false,
            ))),
            _ => Next::Wait,
        })
    }

    fn replied(
        &mut self,
        reply: Reply,
        entries: &mut VecDeque<(Duration, Incoming)>,
        at: Duration,
    ) -> Result<(), String> {
        let ready = || Wait::Client(Outstanding::Idle);
        let mut log = |entry| entries.push_back((at, Incoming::Log(entry)));
        let target = |operation| Entry::Target(self.job, operation, at);
        let old = mem::replace(&mut self.wait, ready());
        self.wait = match (old, reply) {
            (Wait::Client(Outstanding::Transfer { reserve }), reply) => {
                if reserve && matches!(reply, Reply::Done) {
                    self.stdin = Stdin::Empty;
                }
                ready()
            }
            (
                Wait::Client(Outstanding::Starting {
                    command,
                    argv,
                    stdin,
                }),
                Reply::Done,
            ) => {
                log(target(Targeted::Run {
                    command,
                    argv,
                    stdin,
                }));
                Wait::Client(Outstanding::Running(command))
            }
            (Wait::Client(Outstanding::Starting { .. }), Reply::Failed(_)) => ready(),
            (Wait::Kill(command, mut wait), reply) => match wait.replied(reply) {
                Ok(None) => Wait::Kill(command, wait),
                Ok(Some(status)) => {
                    let end = if matches!(self.end, End::Cut(Cut::TimedOut)) {
                        CommandEnd::TimedOut
                    } else {
                        CommandEnd::Exited(status)
                    };
                    Wait::Logs(command, end)
                }
                Err(why) => {
                    return Err(format!("stopping the shared call's command failed: {why}"));
                }
            },
            (wait @ (Wait::Logs(command, _) | Wait::Client(Outstanding::Logs(command))), reply) => {
                if let Reply::Failed(reason) = reply {
                    log(target(Targeted::IncompleteLog { command, reason }));
                }
                if let Wait::Logs(_, end) = wait {
                    log(target(Targeted::Ended { command, end }));
                }
                ready()
            }
            (Wait::Clear, Reply::Done) => {
                self.stdin = Stdin::Empty;
                ready()
            }
            (Wait::Clear, Reply::Failed(why)) => {
                return Err(format!("clearing the shared call's stdin failed: {why}"));
            }
            _ => return Err("unexpected reply while releasing a shared job".into()),
        };
        Ok(())
    }
}

pub(super) struct Drain {
    pub(super) result: Result<(), Stopped>,
    completions: Vec<Ready>,
    work: Work,
}

struct Work {
    start: Duration,
    sockets: BTreeSet<u64>,
}

impl Owner<'_> {
    pub(super) fn shutdown(
        &mut self,
        io: &mut dyn Shutdown,
        result: Result<(), Stopped>,
    ) -> ControlFlow<Result<(), Stopped>, Drain> {
        let interrupted = matches!(result, Err(Stopped::Interrupted(_)));
        let result =
            crate::failed_also(result, self.abandon_models(io, None, route::Cut::Cancelled));
        io.begin_drain();
        if interrupted {
            match self.interrupt_work(io) {
                Ok(work) if !work.sockets.is_empty() => {
                    return ControlFlow::Continue(Drain {
                        result,
                        completions: Vec::new(),
                        work,
                    });
                }
                Ok(_) => {}
                Err(why) => return ControlFlow::Break(crate::failed_also(result, Err(why))),
            }
        }
        ControlFlow::Break(result)
    }

    pub(super) fn drain(
        &mut self,
        io: &mut dyn Shutdown,
        mut drain: Drain,
    ) -> ControlFlow<Result<(), Stopped>, Drain> {
        let finished = match self.drain_work(io, &mut drain.work, &mut drain.completions) {
            Ok(ControlFlow::Continue(())) => return ControlFlow::Continue(drain),
            Ok(ControlFlow::Break(())) => Ok(()),
            Err(why) => Err(why),
        };
        let result = crate::failed_also(drain.result, finished);
        ControlFlow::Break(crate::failed_also(
            result,
            super::provision::drained(drain.completions),
        ))
    }

    // A signal stops decisions. Established work targets and runners can still supply logs
    // within one startup interval, as in the work phase's teardown budget.
    fn interrupt_work(&mut self, io: &mut dyn Shutdown) -> Result<Work, String> {
        let start = io.now();
        let sockets = self
            .slots
            .iter()
            .filter(|(_, slot)| matches!(slot.which, Which::Shared(_) | Which::Lease(..)))
            .filter_map(|(&id, slot)| match slot.stage {
                Stage::Idle(_)
                | Stage::Lease(_)
                | Stage::Running(_)
                | Stage::Releasing(_)
                | Stage::Closing { .. } => Some(id),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        if sockets.is_empty() {
            return Ok(Work { start, sockets });
        }
        // Free the streams for Freeze while both endpoints are still registered.
        for &id in &sockets {
            self.drop_transfers(io, id, "the run was interrupted")?;
        }
        self.trees.keep(&sockets);
        io.stop_work(&sockets)
            .context("stopping work before collection")?;
        for &id in &sockets {
            self.interrupt_slot(io, id)?;
        }
        Ok(Work { start, sockets })
    }

    fn drain_work(
        &mut self,
        io: &mut dyn Shutdown,
        work: &mut Work,
        completions: &mut Vec<Ready>,
    ) -> Result<ControlFlow<()>, String> {
        let Work { start, sockets } = work;
        // The final judge's leases may still be active past the work teardown.
        let mut until = self.core.hard_end();
        for &id in &*sockets {
            if matches!(self.slots[&id].stage, Stage::Idle(_)) {
                self.retire(io, id, None)?;
            }
            let slot = self.slots.get_mut(&id).ok_or("missing cleanup session")?;
            if matches!(slot.stage, Stage::Deleting) {
                continue;
            }
            let due = slot
                .by
                .min(self.core.hard_end())
                .min(start.saturating_add(self.placed.startup(slot.which.role())));
            slot.by = due;
            if io.now() >= due {
                self.delete(io, id)?;
            } else {
                until = until.min(due);
            }
        }
        sockets.retain(|id| !matches!(self.slots[id].stage, Stage::Deleting));
        let wait = until.saturating_sub(io.now());
        if sockets.is_empty() {
            return Ok(ControlFlow::Break(()));
        }
        if wait.is_zero() {
            return Ok(ControlFlow::Continue(()));
        }
        if let Some(done) = self.trees.start(io)? {
            // An immediate completion can close a socket or free a work
            // target for collection. Recompute the wait in either case.
            self.tree_ready(io, done, Some(sockets))?;
            return Ok(ControlFlow::Continue(()));
        }
        for event in io
            .wait_for_cleanup(wait, completions)
            .context("waiting for work target output")?
        {
            match event {
                Ready::Tree(done) => self.tree_ready(io, done, Some(sockets))?,
                Ready::Socket(id) if io.now() < until && sockets.contains(&id) => {
                    self.socket(io, id)?;
                }
                Ready::Socket(_) => {}
                _ => return Err("unexpected cleanup completion".into()),
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn interrupt_slot(&mut self, io: &mut dyn Io, id: u64) -> Result<(), String> {
        let slot = &self.slots[&id];
        if let Which::Lease(lease, ..) = slot.which {
            if self.leases[&lease].open() {
                self.close_lease(io, lease)?;
            }
            return Ok(());
        }
        self.finish_shared(io, id, End::Cut(Cut::Stopped))
    }
}

impl<'w> Owner<'w> {
    pub(super) fn shared_call(
        &mut self,
        io: &mut dyn Io,
        target: TargetId,
        mut call: Box<Call<'w>>,
    ) -> Result<(), String> {
        let id = *self.shared.get(&target).ok_or("unknown shared target")?;
        if let Some(slot) = self.slots.get_mut(&id)
            && let Stage::Idle(stdin) = &mut slot.stage
        {
            call.target.stdin = mem::take(stdin);
            slot.collector
                .retarget(Which::Call(call.job, target, 0), self.placed.workflow());
            self.bind(Caller::Job(call.job), id, None);
            return self.run_call(io, id, call);
        }
        // The core can admit an earlier request before it observes SharedFailed.
        self.end_shared_job(
            io,
            call.job,
            call.owner,
            Err("the shared sandbox is unavailable".into()),
        )
    }

    pub(super) fn run_call(
        &mut self,
        io: &dyn Io,
        id: u64,
        call: Box<Call<'w>>,
    ) -> Result<(), String> {
        let slot = self
            .slots
            .get_mut(&id)
            .ok_or("no sandbox awaiting a call")?;
        let at = io.now();
        let job = call.job;
        assert_eq!(self.callers[&Caller::Job(job)].id, id);
        slot.owner = call.owner;
        slot.by = at.saturating_add(call.timeout);
        slot.stage = Stage::Running(call);
        self.events
            .push_back((at, Incoming::Decision(Event::CallStarted { job })));
        self.compute.push_back(job);
        Ok(())
    }

    pub(super) fn finish_shared(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        end: End,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("unknown shared sandbox")?;
        if slot.session.unsent_start() {
            return self.disconnected(
                io,
                id,
                "the shared call stopped while sending its command".into(),
            );
        }
        let previous = mem::replace(&mut slot.stage, Stage::Idle(Stdin::Unused));
        let Stage::Running(mut call) = previous else {
            slot.stage = previous;
            return Ok(());
        };
        self.reads.cancel(io, call.job);
        slot.by = io
            .now()
            .saturating_add(call.timeout)
            .min(self.core.teardown_due());
        slot.stage = Stage::Releasing(Box::new(Release {
            job: call.job,
            end,
            stdin: mem::take(&mut call.target.stdin),
            wait: Wait::Client(call.target.outstanding()),
        }));
        self.release_reply(io, id, None)
    }

    pub(super) fn release_reply(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        reply: Option<Reply>,
    ) -> Result<(), String> {
        let slot = self.slots.get_mut(&id).ok_or("unknown shared sandbox")?;
        let Stage::Releasing(release) = &mut slot.stage else {
            return Err("no shared job to release".into());
        };
        match release.step(reply, &mut self.events, io.now()) {
            Err(why) => self.disconnected(io, id, why),
            Ok(Next::Wait) => Ok(()),
            Ok(Next::Send(command)) => {
                if let Err(why) = slot.send(&mut self.trees, command) {
                    return self.disconnected(io, id, why);
                }
                slot.interest(io, id)
            }
            Ok(Next::Done) => {
                slot.by = self.core.hard_end();
                let owner = slot.owner.take();
                slot.collector.retarget(slot.which, self.placed.workflow());
                let stdin = mem::take(&mut release.stdin);
                let Stage::Releasing(release) = mem::replace(&mut slot.stage, Stage::Idle(stdin))
                else {
                    unreachable!("the shared job was releasing")
                };
                let result = match release.end {
                    End::Returned(result) => result,
                    End::Cut(cut) => Err(cut.reason()),
                };
                self.end_shared_job(io, release.job, owner, result)
            }
        }
    }

    pub(super) fn end_shared_job(
        &mut self,
        io: &dyn Io,
        job: JobId,
        owner: Option<AgentId>,
        result: Result<CallResult, String>,
    ) -> Result<(), String> {
        self.callers.remove(&Caller::Job(job));
        let report = slots::call_report(job, owner, result, &mut self.results, None)?;
        let at = io.now();
        for event in [report, Event::CallTornDown { job }] {
            self.events.push_back((at, Incoming::Decision(event)));
        }
        Ok(())
    }
}
