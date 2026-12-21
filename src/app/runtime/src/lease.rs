//! Leases, each a child of the run ([`child`](super::child)): once its runner is ready, a lease
//! runs the commands and transfers the core orders ([`Order`]), one at a time, and the core is told
//! how each ended. A command that runs past its timeout, if it has one, is killed alone
//! ([`Session::kill`]). The core's stop closes the lease: its runner is frozen, and its `out`, and
//! the log of a command that still ran, are collected.
//!
//! A runner's sandbox holds a session for `main` and for each of its companions. A command or a
//! transfer goes to the session of the container that it names ([`held_by`]). The end of any
//! session fails the lease.

use std::fmt;
use std::num::NonZeroU64;
use std::time::Duration;

use decision::{Direction, Event, LeaseId};
use gateway::{Arrival, Process, Put, Session, Trees};
use schema::ir::{AbsolutePath, Argv, Container, Env};
use schema::sandbox::op::{CommandEnd, TransferEnd};
use schema::sandbox::{Launch, RelativePath, command_env, dir_mode, log_dir, pumpkin_dir};
use schema::workflow::{ContainerId, Runner};
use stdx::Context;
use stdx::time::Clock as _;

use super::child::{Child, End, Message};
use super::record::Part;
use super::sandbox::Sessions;
use super::{Clock, Host, Inbox};

pub enum Order {
    Run(Run),
    Transfer(Transfer),
}

/// The core's order to copy a tree between the holder's sandbox and a lease's runner, as its
/// `number`th command or transfer.
pub struct Transfer {
    pub number: u64,
    pub container: ContainerId,
    pub direction: Direction,
    /// The most bytes of files it may move.
    pub max_bytes: NonZeroU64,
    /// The holder's sandbox's trees.
    pub holder: Trees,
}

/// The core's order to run a command in a lease's runner, its `command`th.
pub struct Run {
    pub command: u64,
    pub container: ContainerId,
    pub argv: Argv,
    /// The longest it may run, if it has a bound of its own.
    pub timeout: Option<Duration>,
    pub required_output: bool,
}

struct Running {
    command: u64,
    container: ContainerId,
    process: Process,
    /// When it is to be killed, since the run started, until it has been.
    kill_at: Option<Duration>,
    timed_out: bool,
    required_output: bool,
}

/// One of a runner's containers, as a lease's commands run in it.
struct Held<'a, C> {
    session: &'a mut Session<C>,
    cwd: &'a AbsolutePath,
    /// The variables added to the environment of each of its commands.
    env: &'a Env,
}

fn held_by<'a, C>(
    runner: &'a Runner,
    sessions: &'a mut Sessions<C>,
    container: ContainerId,
) -> Held<'a, C> {
    match container {
        ContainerId::Main => Held {
            session: &mut sessions.main,
            cwd: &runner.cwd,
            env: &runner.env,
        },
        ContainerId::Companion(id) => {
            let companion = runner.companion(id);
            Held {
                session: sessions.companion(id),
                cwd: &companion.cwd,
                env: &companion.env,
            }
        }
    }
}

/// A lease, as its thread drives it.
#[derive(Clone, Copy)]
pub struct Leased<'r> {
    pub lease: LeaseId,
    pub runner: &'r Runner,
    /// By when what the lease puts in its sandbox, each command's start and each kill are done,
    /// as a time since the run started.
    pub start: Duration,
}

pub fn run<H: Host>(leased: &Leased<'_>, child: &mut Child<'_, H, Order>) {
    super::child::run(child, None, |child, sessions| {
        End::Event(drive(leased, child, sessions))
    });
}

/// Runs the commands the core orders in `child`'s sandbox, whose sessions are `sessions`, until
/// the core's stop, and returns the report of the lease's end.
fn drive<H: Host>(
    leased: &Leased<'_>,
    child: &mut Child<'_, H, Order>,
    sessions: &mut Sessions<H::Clock>,
) -> Event {
    let Leased { lease, runner, .. } = *leased;
    let failed = |reason: String| Event::LeaseFailed { lease, reason };
    // What reached the lease as its sandbox started. The core's stop ends it. Otherwise the
    // first end of a session fails it, as an end that comes once it is ready does.
    let mut early = None;
    while let Some(message) = child.inbox.take() {
        match message {
            Message::Stop => return Event::LeaseEnded { lease },
            Message::Session(container, _, Arrival::Ended { reason }) => {
                early.get_or_insert((container, reason));
            }
            // The core orders a lease nothing until it is ready, and none of its commands runs.
            Message::Session(
                _,
                _,
                Arrival::Exited { .. }
                | Arrival::Op(_)
                | Arrival::Refused(_)
                | Arrival::ModelRequest(_),
            )
            | Message::Order(_) => {}
        }
    }
    if let Some((container, reason)) = early {
        return failed(ended(runner, container, &reason));
    }
    if let Err(error) = child.files.begin_lease_log() {
        return failed(format!(
            "the lease's log can't be made in the record: {error}"
        ));
    }
    child.event(Event::LeaseReady { lease });
    let mut running = None;
    let served = serve(leased, child, sessions, &mut running);
    let by = child.deadlines.collect;
    let freezing =
        |container: &dyn fmt::Display| format!("freezing the runner's `{container}` failed");
    if let Err(reason) = (sessions.main.freeze(by)).context(freezing(&Container::Main)) {
        return failed(served.err().unwrap_or(reason));
    }
    if let Some(running) = running {
        let (dir, container) = (command_dir(running.command), running.container);
        let session = held_by(runner, sessions, container).session;
        // `main` is frozen. A companion is frozen only for the log of a command that still ran in
        // it. So its freeze's failure leaves that log incomplete, and no more.
        let frozen = match container {
            ContainerId::Main => Ok(()),
            ContainerId::Companion(id) => {
                (session.freeze(by)).context(freezing(&runner.companion(id).name))
            }
        };
        if let Err(error) = frozen.and_then(|()| {
            child
                .files
                .lease_command(running.command)
                .collect(session, &dir, by)
        }) {
            child.note(format!("lease {}'s {dir} is incomplete: {error}", lease.0));
        }
    }
    if let Err(error) = child.files.collect_part(&mut sessions.main, &Part::Out, by) {
        child.note(format!("lease {}'s out is incomplete: {error}", lease.0));
    }
    served.map_or_else(failed, |()| Event::LeaseEnded { lease })
}

/// Runs the commands and transfers the core orders in `child`'s sandbox, whose sessions are
/// `sessions`, one at a time, until the core's stop, which leaves in `running` the command that
/// still runs then, if one does; or fails with why the runner failed first.
#[expect(clippy::too_many_lines, reason = "one arm per kind of message")]
fn serve<H: Host>(
    leased: &Leased<'_>,
    child: &mut Child<'_, H, Order>,
    sessions: &mut Sessions<H::Clock>,
    running: &mut Option<Running>,
) -> Result<(), String> {
    let Leased {
        lease,
        runner,
        start: by_start,
    } = *leased;
    // What a transfer took from the inbox as it cut it short, to act on next.
    let mut held = None;
    loop {
        let kill_at = running.as_ref().and_then(|running| running.kill_at);
        let message = held
            .take()
            .or_else(|| child.inbox.wait(kill_at.unwrap_or(Duration::MAX)));
        match message {
            None => {
                if let Some(running) = running {
                    let session = held_by(runner, sessions, running.container).session;
                    kill(child, by_start, running, session)?;
                }
            }
            Some(Message::Stop) => return Ok(()),
            Some(Message::Order(Order::Transfer(order))) => {
                let trees = held_by(runner, sessions, order.container).session.trees();
                let end = transfer(child, &trees, &order, &mut held);
                let transfer = order.number;
                child.event(Event::TransferEnded {
                    lease,
                    transfer,
                    end,
                });
            }
            Some(Message::Order(Order::Run(run))) => {
                match start(runner, (&run, by_start), sessions) {
                    Ok(process) => {
                        let kill_at = run.timeout.map(|timeout| child.clock.now() + timeout);
                        *running = Some(Running {
                            command: run.command,
                            container: run.container,
                            process,
                            kill_at,
                            timed_out: false,
                            required_output: run.required_output,
                        });
                    }
                    Err(error) => {
                        let ended = (CommandEnd::Unstarted, String::new(), error);
                        child.event(command_ended(lease, run.command, ended));
                    }
                }
            }
            Some(Message::Session(container, _, Arrival::Exited { process, status })) => {
                // A process of one container may have the number of another's.
                let ran = running.take_if(|running| {
                    running.container == container && running.process == process
                });
                let Some(ran) = ran else {
                    continue;
                };
                let end = if ran.timed_out {
                    CommandEnd::TimedOut
                } else {
                    CommandEnd::Exited(status)
                };
                let session = held_by(runner, sessions, ran.container).session;
                let (stdout, stderr) = outputs(child, ran.command, session, ran.required_output)?;
                child.event(command_ended(lease, ran.command, (end, stdout, stderr)));
            }
            Some(Message::Session(container, _, Arrival::Ended { reason })) => {
                return Err(ended(runner, container, &reason));
            }
            // A type for a passive session's arrivals would split the gateway's `pub` `Arrival` by
            // the kind of session.
            Some(Message::Session(
                _,
                _,
                Arrival::Op(_) | Arrival::Refused(_) | Arrival::ModelRequest(_),
            )) => unreachable!(
                "one of lease {}'s passive sessions handed out an op or a model request, though \
                 each was accepted without an op payload limit and without model requests, so \
                 either ends the session instead, and arrives as its end",
                lease.0
            ),
        }
    }
}

fn ended(runner: &Runner, container: ContainerId, reason: &str) -> String {
    match container {
        ContainerId::Main => format!("the runner's session ended: {reason}"),
        ContainerId::Companion(id) => {
            let name = &runner.companion(id).name;
            format!("the session of the runner's companion `{name}` ended: {reason}")
        }
    }
}

/// Kills `running`, whose timeout has passed, in its container, whose session is `session`. A
/// command that isn't killed runs on until it exits, or the lease ends.
fn kill<H: Host>(
    child: &Child<'_, H, Order>,
    by_start: Duration,
    running: &mut Running,
    session: &mut Session<H::Clock>,
) -> Result<(), String> {
    running.kill_at = None;
    match session.kill(running.process, by_start) {
        Ok(()) => running.timed_out = true,
        Err(error) => {
            let reason = format!("command {} wasn't killed: {error}", running.command);
            if running.required_output {
                return Err(reason);
            }
            child.note(reason);
        }
    }
    Ok(())
}

/// Starts `run` in its container of `runner`'s sandbox, whose sessions are `sessions`, in that
/// container's `cwd` with its `env`. Its output goes in [`command_dir`].
fn start(
    runner: &Runner,
    (run, by): (&Run, Duration),
    sessions: &mut Sessions<impl Clock>,
) -> Result<Process, String> {
    let Held { session, cwd, env } = held_by(runner, sessions, run.container);
    let dir = command_dir(run.command);
    let put = session.put(&pumpkin_dir(), [Put::Dir(dir.clone(), dir_mode())], by);
    put.context(format_args!("making {dir} failed"))?;
    let output = |name: RelativePath| pumpkin_dir().join(&dir.join(&name));
    let launch = Launch {
        argv: run.argv.clone(),
        env: command_env(env),
        cwd: cwd.clone(),
        stdin: None,
        stdout: output(const { RelativePath::from_static("command.stdout") }),
        stderr: output(const { RelativePath::from_static("command.stderr") }),
    };
    (session.start(launch, by)).context("the command didn't start")
}

/// Collects the output of the lease's `command`th command into the lease's record, and returns
/// the ends of its standard output and error.
fn outputs<H: Host>(
    child: &Child<'_, H, Order>,
    command: u64,
    session: &mut Session<H::Clock>,
    required: bool,
) -> Result<(String, String), String> {
    let (dir, by) = (command_dir(command), child.deadlines.collect);
    let output = child.files.lease_command(command);
    if let Err(error) = output.collect(session, &dir, by) {
        let reason = format!("command {command}'s output is incomplete: {error}");
        if required {
            return Err(reason);
        }
        child.note(reason);
    }
    output.tails(required, |reason| child.note(reason))
}

fn transfer<H: Host>(
    child: &mut Child<'_, H, Order>,
    runner: &Trees,
    order: &Transfer,
    held: &mut Option<Message<Order>>,
) -> TransferEnd {
    let mut stopped = || {
        if held.is_none() {
            *held = child.inbox.take();
        }
        held.is_some()
    };
    let by = (&child.clock, child.deadlines.collect);
    let mut warning = None;
    let moved = child
        .files
        .transfer(runner, order, by, &mut stopped, |message| {
            warning = Some(message);
        });
    // The core's stop; the runner's session's end says itself why the transfer failed.
    let cut = matches!(held, Some(Message::Stop));
    if let Some(message) = warning {
        child.note(message);
    }
    match moved {
        Ok((entries, bytes)) => TransferEnd::Moved { entries, bytes },
        Err(reason) if cut => {
            TransferEnd::Failed(format!("the lease's end cut the transfer short: {reason}"))
        }
        Err(reason) => TransferEnd::Failed(reason),
    }
}

fn command_ended(lease: LeaseId, command: u64, ended: (CommandEnd, String, String)) -> Event {
    let (end, stdout, stderr) = ended;
    Event::CommandEnded {
        lease,
        command,
        end,
        stdout,
        stderr,
    }
}

/// `log/<command>`, the directory of the `command`th command's output of a lease's, or of a body's.
pub fn command_dir(command: u64) -> RelativePath {
    log_dir().join(&RelativePath::from(command))
}
