//! The agent's sandbox, which runs the agent's IR command, once its directories, files and
//! standard input are in place, and whose session takes its ops.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, Scope};
use std::time::Duration;

use decision::Event;
use gateway::{IncomingOp, Process, Put, RefusedOp, Session, Trees};
use schema::ir::{AbsolutePath, Dir, File};
use schema::sandbox::op::OpReply;
use schema::sandbox::{ExitStatus, Launch, command_stdin, file_mode, pumpkin_dir};
use schema::workflow::{self, AgentId, TargetId};
use stdx::Context;
use stdx::time::Clock as _;

use super::log::Entry;
use super::record::{Part, SandboxFiles};
use super::sandbox::{Sandboxes, Started, Unstarted, Which, launch};
use super::{Clock, Host, Inbox, Input, Report, Runtime};

/// The agent's sandbox, from when it starts until it is deleted.
pub struct Agent<C> {
    sandbox: Started<C>,
    /// The reserved command, until the driver has reported its exit or the end of its session.
    process: Option<Process>,
    // The start is recorded once, even when the command sends an op before its confirmation.
    launched: bool,
}

impl<C: Clock> Agent<C> {
    /// Creates the sandbox and installs the files its command needs, by `by`, a time on `clock`.
    /// Keeps the session even on a file error so its output and deletion are accounted for by the
    /// usual teardown.
    fn prepare<H: Host<Clock = C>>(
        sandboxes: &Sandboxes<'_, H>,
        agent: &workflow::Agent,
        by: Duration,
        hard_end: Duration,
        inbox: Sender<Input<C>>,
        clock: &C,
    ) -> Result<(Self, Result<Launch, String>), Unstarted> {
        let id = agent.id;
        let ops = Some(sandboxes.workflow().op_payload_limit(id));
        let stamp = clock.clone();
        // The agent's sandbox holds `main` alone.
        let wrap = move |_, arrival| Input::Agent(id, stamp.now(), arrival);
        let which = Which::Agent(id);
        let mut sandbox = sandboxes.start(which, ops, (clock, by), hard_end, inbox, wrap)?;
        let launch = put(&mut sandbox.sessions.main, agent, by).map(|stdin| Launch {
            stdin,
            ..launch(&agent.command)
        });
        Ok((
            Self {
                sandbox,
                process: None,
                launched: false,
            },
            launch,
        ))
    }

    /// The event that the exit of `process`, with `status`, brings the core, if the core still
    /// waits on it as the agent's command: [`Event::AgentExited`]. The agent's end, its command's
    /// exit or its session's end ([`Agent::ended`]), is reported once.
    pub fn exited(
        &mut self,
        agent: AgentId,
        process: Process,
        status: ExitStatus,
    ) -> Option<Event> {
        // What follows a report, or a command that didn't start: the core waits on neither. The
        // loop tears the agent down in the batch that hears of either, so it drops what follows
        // with no agent; this keeps the agent's end reported once whatever the loop does.
        if self.process != Some(process) {
            return None;
        }
        self.process = None;
        Some(Event::AgentExited { agent, status })
    }

    pub fn ended(&mut self, reason: &str) -> Option<String> {
        self.process.take()?;
        Some(format!("the agent's session ended: {reason}"))
    }

    pub fn record_start(&mut self) -> bool {
        self.process.is_some() && !std::mem::replace(&mut self.launched, true)
    }

    pub fn reply(&mut self, op: IncomingOp, reply: OpReply, by: Duration) -> io::Result<()> {
        self.sandbox.sessions.main.reply(op, reply, by)
    }

    pub fn trees(&self) -> Trees {
        self.sandbox.sessions.main.trees()
    }

    pub fn refuse(&mut self, refused: RefusedOp, by: Duration) -> io::Result<()> {
        self.sandbox.sessions.main.refuse(refused, by)
    }

    fn freeze_and_collect(
        &mut self,
        files: &SandboxFiles,
        parts: [Part; 2],
        by: Duration,
        role: &str,
        log: impl Fn(Entry),
    ) -> Option<String> {
        let session = &mut self.sandbox.sessions.main;
        let mut incomplete = None;
        if let Err(error) = session.freeze(by) {
            log(Entry::Note(format!(
                "freezing the agent's sandbox failed: {error}"
            )));
            incomplete = Some(format!("its sandbox wasn't frozen: {error}"));
        }
        let parts = parts.map(|part| {
            let name = part.path();
            let entries = match files.collect_part(session, &part, by) {
                Ok(entries) => entries,
                Err(error) => {
                    let said = format!("{name} is incomplete: {error}");
                    incomplete.get_or_insert(said.clone());
                    return said;
                }
            };
            let (mut files, mut bytes) = (0, 0);
            for entry in entries {
                if let schema::sandbox::Entry::File { size, .. } = entry {
                    files += 1;
                    bytes += size;
                }
            }
            let noun = if files == 1 { "file" } else { "files" };
            format!("{name}, {files} {noun} of {bytes} bytes")
        });
        log(Entry::Note(format!(
            "collected from agent `{role}`'s sandbox: {}",
            parts.join("; ")
        )));
        incomplete
    }
}

const STOP_COLLECT: Duration = Duration::from_secs(10);

impl<'r, H: Host + 'r> Runtime<'r, H> {
    pub fn prepared<'s>(
        &mut self,
        scope: Option<&'s Scope<'s, 'r>>,
        id: AgentId,
        agent: Result<Box<Agent<H::Clock>>, String>,
    ) -> Result<(), String> {
        match agent {
            Ok(agent) => {
                self.agents.insert(id, *agent);
            }
            Err(detail) => {
                let role = &self.workflow().sandbox(id.role()).name;
                self.log.entry(Entry::Note(format!(
                    "agent `{role}`: the agent's sandbox didn't start: {detail}"
                )))?;
            }
        }
        if self.starting.remove(&id) == Some(true)
            && let Some(scope) = scope
        {
            self.finish_agent(scope, id)?;
        }
        Ok(())
    }

    pub fn tear_down_agent<'s>(
        &mut self,
        scope: &'s Scope<'s, 'r>,
        id: AgentId,
    ) -> Result<(), String> {
        if let Some(starting) = self.starting.get_mut(&id) {
            *starting = true;
            return Ok(());
        }
        self.finish_agent(scope, id)
    }

    pub fn stop_agents<'s>(&mut self, scope: &'s Scope<'s, 'r>) -> Result<(), String> {
        let by = self.clock.now().saturating_add(STOP_COLLECT);
        let by = by.min(self.teardown_due);
        for (id, agent) in self.take_agents() {
            // The log first, as there may not be time for both.
            self.collect(scope, (id, agent), [Part::Log, Part::Out], by, drop)?;
        }
        Ok(())
    }

    fn finish_agent<'s>(&mut self, scope: &'s Scope<'s, 'r>, id: AgentId) -> Result<(), String> {
        let Some(agent) = self.agents.remove(&id) else {
            let _ = self.inbox.sender().send(Input::Child(Report::Event(
                self.clock.now(),
                Event::AgentTornDown { agent: id },
            )));
            return self.log.entry(Entry::Note(
                "the agent's sandbox never started: nothing was collected".to_owned(),
            ));
        };
        let (sandboxes, sender, clock) = (self.sandboxes, self.inbox.sender(), self.clock.clone());
        let delete = move |sandbox| {
            let (logged, result) = sandboxes.delete(sandbox);
            for entry in logged {
                let _ = sender.send(Input::Logged(entry));
            }
            let report = match result {
                Ok(_) => Report::Event(clock.now(), Event::AgentTornDown { agent: id }),
                Err(error) => Report::Undeleted(error),
            };
            let _ = sender.send(Input::Child(report));
        };
        let parts = [Part::Out, Part::Log];
        self.collect(scope, (id, agent), parts, self.teardown_due, delete)
    }

    fn collect<'s>(
        &self,
        scope: &'s Scope<'s, 'r>,
        (id, mut agent): (AgentId, Agent<H::Clock>),
        parts: [Part; 2],
        by: Duration,
        then: impl FnOnce(Started<H::Clock>) + Send + 's,
    ) -> Result<(), String> {
        let files = self.record.sandbox(Which::Agent(id), self.workflow());
        let role = &self.workflow().sandbox(id.role()).name;
        let sender = self.inbox.sender();
        let collect = move || {
            let log = |entry| {
                let _ = sender.send(Input::Logged(entry));
            };
            let incomplete = agent.freeze_and_collect(&files, parts, by, role.as_str(), log);
            log(Entry::AgentCollected(id, incomplete));
            then(agent.sandbox);
        };
        let thread = thread::Builder::new().spawn_scoped(scope, collect);
        thread
            .map(drop)
            .context("starting the agent's teardown thread")
    }

    /// Deletes the sandbox first, so that the failure can say in what state its provider found it.
    pub fn lose_agent<'s>(
        &mut self,
        scope: &'s Scope<'s, 'r>,
        id: AgentId,
        reason: String,
    ) -> Result<(), String> {
        let (sandboxes, sender, clock) = (self.sandboxes, self.inbox.sender(), self.clock.clone());
        let lose = move || {
            let (logged, deleted) = sandboxes.lost(Which::Agent(id));
            for entry in logged {
                let _ = sender.send(Input::Logged(entry));
            }
            let report = match deleted {
                Ok(there) => {
                    let reason = reason + &there;
                    Report::Event(clock.now(), Event::AgentFailed { agent: id, reason })
                }
                Err(error) => Report::Undeleted(error),
            };
            let _ = sender.send(Input::Child(report));
        };
        let thread = thread::Builder::new().spawn_scoped(scope, lose);
        thread.map(drop).context("starting a lost agent's thread")
    }

    pub fn start_agents<'s>(&mut self, scope: &'s Scope<'s, 'r>) -> Result<(), String> {
        let workflow = self.workflow();
        let sandboxes = self.sandboxes;
        // An agent's sandbox is torn down, and what it holds collected, by the teardown's end.
        let hard_end = self.teardown_due;
        let mut ready = self.clock.inbox();
        let mut gates = BTreeMap::new();
        self.start_residents(scope, &ready.sender())?;
        let mut startup = self
            .residents
            .keys()
            .map(|target| self.placed.startup(target.role()))
            .max()
            .unwrap_or_default();
        for role in workflow.agents() {
            let id = role.id;
            self.serve(decision::Caller::Agent(id));
            let clock = self.clock.clone();
            let inbox = self.inbox.sender();
            let bound = self.placed.startup(id.role());
            let prepare = move || Agent::prepare(sandboxes, role, bound, hard_end, inbox, &clock);
            startup = startup.max(bound);
            self.starting.insert(id, false);
            let (release, gate) = mpsc::channel();
            let worker = Worker {
                id,
                clock: self.clock.clone(),
                notices: ready.sender(),
                inbox: self.inbox.sender(),
                gate,
            };
            thread::Builder::new()
                .spawn_scoped(scope, move || worker.start(prepare(), sandboxes, bound))
                .context("starting the agent's setup thread")?;
            gates.insert(id, release);
        }
        self.release_agents(startup, gates, &mut ready)
    }

    fn log_waits(&mut self) -> Result<(), String> {
        while let Some(input) = self.inbox.take() {
            match input {
                Input::Logged(waits @ Entry::Waits { .. }) => self.log.entry(waits)?,
                other => self.held.push_back(other),
            }
        }
        Ok(())
    }

    fn release_agents(
        &mut self,
        startup: Duration,
        mut gates: BTreeMap<AgentId, Sender<Duration>>,
        ready: &mut impl Inbox<(Duration, Ready)>,
    ) -> Result<(), String> {
        let mut releases = Vec::new();
        let mut failures = Vec::new();
        let mut waiting: BTreeSet<_> = self.residents.keys().copied().collect();
        // Those that miss it are heard out, as only they know why.
        let heard = startup.saturating_add(REASON_WITHIN);
        while !gates.is_empty() || !waiting.is_empty() {
            if super::interruption::signal().is_some() {
                return Ok(());
            }
            self.log_waits()?;
            // Even after the driver wakes past the bound, take notices already queued.
            let now = self.clock.now();
            let until = heard.min(now.saturating_add(super::LOOK));
            let Some((at, notice)) = ready.wait(until) else {
                if now >= heard {
                    break;
                }
                continue;
            };
            match notice {
                Ready::Agent(id, status) => {
                    if let Some(release) = gates.remove(&id) {
                        let reason = match status {
                            Ok(()) if at <= self.placed.startup(id.role()) => {
                                releases.push((id, release));
                                continue;
                            }
                            Ok(()) => SETUP_EXPIRED.to_owned(),
                            Err(reason) => reason,
                        };
                        failures.push(Event::AgentFailed { agent: id, reason });
                    }
                }
                Ready::Shared(target, status) => {
                    waiting.remove(&target);
                    if let Some(resident) = self.residents.get_mut(&target) {
                        match status {
                            Ok(()) if at <= self.placed.startup(target.role()) => {}
                            Ok(()) => {
                                let expired = SHARED_EXPIRED.to_owned();
                                failures.extend(resident.fail(target, at, expired));
                            }
                            Err(reason) => failures.extend(resident.fail(target, at, reason)),
                        }
                    }
                }
            }
        }
        if super::interruption::signal().is_some() {
            return Ok(());
        }
        let at = self.clock.now();
        self.pending.push_back((at, Event::WorkStarted));
        failures.extend(gates.into_keys().map(|agent| Event::AgentFailed {
            agent,
            reason: SETUP_EXPIRED.to_owned(),
        }));
        for target in waiting {
            if let Some(resident) = self.residents.get_mut(&target) {
                failures.extend(resident.fail(target, at, SHARED_EXPIRED.to_owned()));
            }
        }
        self.pending
            .extend(failures.into_iter().map(|event| (at, event)));
        let end = at
            .min(startup)
            .saturating_add(self.workflow().work_deadline());
        for (id, release) in releases {
            let _ = release.send(end.min(at.saturating_add(self.placed.startup(id.role()))));
        }
        Ok(())
    }
}

const REASON_WITHIN: Duration = Duration::from_secs(15);

const SETUP_EXPIRED: &str = "the agent's setup missed the startup deadline";

const SHARED_EXPIRED: &str = "the shared role's setup missed the startup deadline";

pub enum Ready {
    Agent(AgentId, Result<(), String>),
    Shared(TargetId, Result<(), String>),
}

struct Worker<C> {
    id: AgentId,
    clock: C,
    notices: Sender<(Duration, Ready)>,
    inbox: Sender<Input<C>>,
    gate: Receiver<Duration>,
}

impl<C: Clock> Worker<C> {
    fn start(
        self,
        prepared: Result<(Agent<C>, Result<Launch, String>), Unstarted>,
        sandboxes: &Sandboxes<'_, impl Host<Clock = C>>,
        by: Duration,
    ) {
        let id = self.id;
        let (mut agent, launch) = match prepared {
            Ok(prepared) => prepared,
            Err(failure) => {
                let reason = format!("the agent's sandbox didn't start: {}", failure.reason());
                let _ = self
                    .notices
                    .send((self.clock.now(), Ready::Agent(id, Err(reason))));
                match failure.dispose(sandboxes) {
                    Ok(detail) => {
                        let _ = self.inbox.send(Input::Prepared(id, Err(detail)));
                    }
                    Err(reason) => {
                        let _ = self.inbox.send(Input::Child(Report::Undeleted(reason)));
                    }
                }
                return;
            }
        };
        let start = launch.and_then(|launch| {
            let (process, send) = agent
                .sandbox
                .sessions
                .main
                .prepare_start(by)
                .context("reserving the agent's command")?;
            agent.process = Some(process);
            Ok(move |by| send(launch, by))
        });
        // The driver owns the session before any command may send an op or exit.
        let _ = self.inbox.send(Input::Prepared(id, Ok(Box::new(agent))));
        let status = start.as_ref().map(|_| ()).map_err(Clone::clone);
        let _ = self
            .notices
            .send((self.clock.now(), Ready::Agent(id, status)));
        if let Ok(start) = start
            && let Ok(end) = self.gate.recv()
            && super::interruption::signal().is_none()
        {
            let result = start(end).context("the agent's command didn't start");
            let _ = self
                .inbox
                .send(Input::Launched(id, self.clock.now(), result));
        }
    }
}

/// Puts `agent`'s directories and files in its sandbox, at `/`, then its standard input's text,
/// if it has one, at [`command_stdin()`], by `by`. Returns where the standard input is.
fn put(
    session: &mut Session<impl Clock>,
    agent: &workflow::Agent,
    by: Duration,
) -> Result<Option<AbsolutePath>, String> {
    let dirs = (agent.dirs.iter()).map(|Dir { path, mode }| Put::Dir(path.relative(), *mode));
    let files = (agent.files.iter()).map(|file| {
        let File {
            path,
            mode,
            content,
        } = file;
        Put::File(path.relative(), *mode, content.as_bytes())
    });
    (session.put(&AbsolutePath::root(), dirs.chain(files), by))
        .context("the agent's files can't be put below `/`")?;
    let Some(text) = &agent.stdin else {
        return Ok(None);
    };
    let stdin = command_stdin();
    let put = [Put::File(stdin.clone(), file_mode(), text.as_bytes())];
    (session.put(&pumpkin_dir(), put, by)).context("the agent's standard input can't be put")?;
    Ok(Some(pumpkin_dir().join(&stdin)))
}
