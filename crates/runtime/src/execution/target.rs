//! Each target alternates between one worker slice and one sandbox request.

use std::mem;

use decision::JobId;
use schema::ir::{Argv, TargetLifetime};
use schema::sandbox::op::{CommandEnd, SessionOp};
use schema::sandbox::{RESULT_MAX_BYTES, command_env, dir_mode, file_mode, pumpkin_dir};
use schema::workflow;
use worker::{Answer, Body, Request, Waiting};

use super::{
    AbsolutePath, Bytes, CallResult, Collection, Command, ExitStatus, Launch, Part, PayloadRef,
    RelativePath, Reply, Root, Step, Targeted, command_dir,
};
use crate::body::{GOT, Stdin};
use crate::record::reference;
use crate::sandbox::PUMPKIN;
use crate::scoped::Operation;

const INPUT: RelativePath = RelativePath::from_static("input");
const STDOUT: RelativePath = RelativePath::from_static("command.stdout");

pub(super) struct Target<'a> {
    state: State<'a>,
    role: &'a workflow::Target,
    inputs: Vec<PayloadRef>,
    commands: u64,
    gets: u64,
    shared: Option<JobId>,
    pub(super) stdin: Stdin,
}

enum State<'a> {
    Compute(Body<'a>),
    Waiting(Waiting<'a>, Pending),
    Finished,
}

enum Pending {
    Runner(Operation),
    File(AbsolutePath, PayloadRef),
    Put(AbsolutePath, PayloadRef),
    Get(AbsolutePath),
    Directory(Run, Option<usize>),
    Reserve(Run, PayloadRef),
    Stdin(Run, PayloadRef),
    Input(Run, PayloadRef),
    Start(Run, Option<PayloadRef>),
    Exit {
        command: u64,
        capture: bool,
    },
    Logs {
        command: u64,
        status: Result<(), String>,
    },
    Capture(u64),
}

struct Run {
    command: u64,
    argv: Argv,
    capture: bool,
}

pub(super) enum Outstanding {
    Idle,
    Transfer {
        reserve: bool,
    },
    Starting {
        command: u64,
        argv: Argv,
        stdin: Option<PayloadRef>,
    },
    Running(u64),
    Logs(u64),
}

enum Next {
    Session(decision::Request, Operation),
    Send(Command, Pending),
    Load(PayloadRef, Pending),
    Wait(Pending),
    Answer(Answer),
}

impl<'a> Target<'a> {
    pub(super) fn new(
        body: Body<'a>,
        role: &'a workflow::Target,
        inputs: Vec<PayloadRef>,
        job: JobId,
    ) -> Self {
        Self {
            state: State::Compute(body),
            role,
            inputs,
            commands: 0,
            gets: 0,
            shared: (role.lifetime == TargetLifetime::WorkPhase).then_some(job),
            stdin: Stdin::Unused,
        }
    }

    pub(super) fn computing_fuel(&self) -> Option<u64> {
        match &self.state {
            State::Compute(body) => Some(body.remaining_fuel()),
            State::Waiting(..) | State::Finished => None,
        }
    }

    pub(super) fn step(&mut self, reply: Option<Reply>, log: &mut Vec<Targeted>) -> Step {
        let (waiting, next) = match (mem::replace(&mut self.state, State::Finished), reply) {
            (State::Compute(body), None) => match body.step() {
                Ok(worker::Step::Compute(body)) => return self.compute(body),
                Ok(worker::Step::Finished(values)) => {
                    return Step::Finish(CallResult::returned_by(values));
                }
                Ok(worker::Step::Ask(request, waiting)) => (waiting, self.request(request)),
                Err(why) => return Step::Finish(Err(why)),
            },
            (State::Waiting(waiting, pending), Some(reply)) => {
                (waiting, self.reply(pending, reply, log))
            }
            _ => unreachable!("the owner steps a live body with a reply only after Send or Wait"),
        };
        // Return sandbox failures through the interpreter so it can name the call site.
        let answer = match next {
            Ok(Next::Send(command, pending)) => {
                self.state = State::Waiting(waiting, pending);
                return Step::Send(command);
            }
            Ok(Next::Load(payload, pending)) => {
                self.state = State::Waiting(waiting, pending);
                return Step::Load(payload);
            }
            Ok(Next::Session(request, operation)) => {
                self.state = State::Waiting(waiting, Pending::Runner(operation));
                return Step::Session(request, operation);
            }
            Ok(Next::Wait(pending)) => {
                self.state = State::Waiting(waiting, pending);
                return Step::Wait;
            }
            Ok(Next::Answer(answer)) => Ok(answer),
            Err(why) => Err(why),
        };
        match waiting.resume(&answer) {
            Ok(body) => self.compute(body),
            Err(why) => Step::Finish(Err(why)),
        }
    }

    fn compute(&mut self, body: Body<'a>) -> Step {
        self.state = State::Compute(body);
        Step::Compute
    }

    pub(super) fn interrupted(&self) -> Option<Collection> {
        match self.state {
            State::Waiting(_, Pending::Exit { command, .. }) => {
                Some(output(self.shared, command, false))
            }
            _ => None,
        }
    }

    pub(super) fn discard(&mut self) {
        self.state = State::Finished;
    }

    pub(super) fn outstanding(self) -> Outstanding {
        let State::Waiting(_, pending) = self.state else {
            return Outstanding::Idle;
        };
        match pending {
            Pending::File(..) | Pending::Stdin(..) | Pending::Runner(_) => Outstanding::Idle,
            Pending::Start(run, stdin) => Outstanding::Starting {
                command: run.command,
                argv: run.argv,
                stdin,
            },
            Pending::Exit { command, .. } => Outstanding::Running(command),
            Pending::Reserve(..) => Outstanding::Transfer { reserve: true },
            Pending::Put(..) | Pending::Get(_) | Pending::Directory(..) | Pending::Input(..) => {
                Outstanding::Transfer { reserve: false }
            }
            Pending::Logs { command, .. } | Pending::Capture(command) => Outstanding::Logs(command),
        }
    }

    fn input(&self, slot: usize) -> Result<&PayloadRef, String> {
        self.inputs
            .get(slot)
            .ok_or_else(|| format!("this call has no input in slot {slot}"))
    }

    fn request(&mut self, request: Request) -> Result<Next, String> {
        match request {
            Request::Put { path, input_slot } => {
                let put = self.input(input_slot)?.clone();
                Ok(Next::Load(put.clone(), Pending::File(path, put)))
            }
            Request::Get { path } => self.get(path),
            Request::Run { argv } => Ok(self.run(argv, false, None)),
            Request::Capture { argv, stdin } => Ok(self.run(argv, true, stdin)),
            Request::RunnerOpen { grant } => Ok(runner(
                grant,
                SessionOp::Open {
                    instance_seconds: None,
                },
                Operation::Open,
            )),
            Request::RunnerClose { grant, lease } => {
                Ok(runner(grant, SessionOp::Close { lease }, Operation::Close))
            }
            Request::RunnerRun {
                grant,
                lease,
                container,
                argv,
                timeout_seconds,
            } => Ok(runner(
                grant,
                SessionOp::Run {
                    lease,
                    container,
                    argv,
                    timeout_seconds,
                },
                Operation::Run,
            )),
            Request::RunnerGet {
                grant,
                lease,
                container,
                from,
                to,
            } => Ok(runner(
                grant,
                SessionOp::Get {
                    lease,
                    container,
                    from,
                    to,
                },
                Operation::Copy,
            )),
            Request::RunnerPut {
                grant,
                lease,
                container,
                tree,
                to,
            } => Ok(runner(
                grant,
                SessionOp::Put {
                    lease,
                    container,
                    tree,
                    to,
                    replace: false,
                },
                Operation::Copy,
            )),
        }
    }

    fn get(&mut self, path: AbsolutePath) -> Result<Next, String> {
        let (_, name) = file(&path)?;
        self.gets += 1;
        let collect = Collection {
            path: path.clone(),
            into: const { RelativePath::from_static("got") }.join(&RelativePath::from(self.gets)),
            limits: GOT,
            read: Some(name),
        };
        Ok(Next::Send(Command::Collect(collect), Pending::Get(path)))
    }

    fn run(&mut self, argv: Argv, capture: bool, stdin: Option<usize>) -> Next {
        let command = self.commands;
        self.commands += 1;
        let dir = if self.shared.is_some() {
            Command::Put {
                dir: output_path(self.shared, command),
                root: Root::Kept,
                parts: Vec::new(),
            }
        } else {
            Command::Put {
                dir: pumpkin_dir(),
                root: Root::Kept,
                parts: vec![Part::Dir(command_dir(command), dir_mode())],
            }
        };
        let run = Run {
            command,
            argv,
            capture,
        };
        Next::Send(dir, Pending::Directory(run, stdin))
    }

    fn prepare(&self, run: Run, slot: Option<usize>) -> Result<Next, String> {
        let Some(slot) = slot else {
            return Ok(self.start(run, None));
        };
        let input = self.input(slot)?.clone();
        if self.shared.is_some() && matches!(self.stdin, Stdin::Unused) {
            return Ok(Next::Send(
                Command::Put {
                    dir: Stdin::DIR,
                    root: Root::New,
                    parts: Vec::new(),
                },
                Pending::Reserve(run, input),
            ));
        }
        Ok(Next::Load(input.clone(), Pending::Stdin(run, input)))
    }

    fn start(&self, run: Run, stdin: Option<PayloadRef>) -> Next {
        let dir = output_path(self.shared, run.command);
        let launch = Launch {
            argv: run.argv.clone(),
            env: command_env(&self.role.env),
            cwd: self.role.cwd.clone(),
            stdin: stdin.as_ref().map(|_| Stdin::DIR.join(&INPUT)),
            stdout: dir.join(&STDOUT),
            stderr: dir.join(&const { RelativePath::from_static("command.stderr") }),
        };
        Next::Send(Command::Start(launch), Pending::Start(run, stdin))
    }

    fn stage(&mut self, run: Run, input: PayloadRef, bytes: Bytes) -> Next {
        let cmd = Command::Put {
            dir: Stdin::DIR,
            root: match self.stdin {
                Stdin::Unused => Root::New,
                Stdin::Empty => Root::Kept,
                Stdin::Staged => Root::Replaced,
            },
            parts: vec![Part::File(INPUT, file_mode(), bytes)],
        };
        self.stdin = Stdin::Staged;
        Next::Send(cmd, Pending::Input(run, input))
    }

    fn reply(
        &mut self,
        pending: Pending,
        reply: Reply,
        log: &mut Vec<Targeted>,
    ) -> Result<Next, String> {
        match pending {
            Pending::Runner(operation) => runner_answer(operation, reply),
            Pending::File(path, put) => {
                let (dir, name) = file(&path)?;
                let cmd = Command::Put {
                    dir,
                    root: Root::Kept,
                    parts: vec![Part::File(name, file_mode(), loaded(reply)?)],
                };
                Ok(Next::Send(cmd, Pending::Put(path, put)))
            }
            Pending::Reserve(run, input) => {
                done(reply).map_err(|why| {
                    format!("reserving the command's stdin directory failed: {why}")
                })?;
                self.stdin = Stdin::Empty;
                Ok(Next::Load(input.clone(), Pending::Stdin(run, input)))
            }
            Pending::Stdin(run, input) => Ok(self.stage(run, input, loaded(reply)?)),
            Pending::Put(path, put) => {
                done(reply)
                    .map_err(|why| format!("putting the payload at {path} failed: {why}"))?;
                log.push(Targeted::Put { path, put });
                Ok(Next::Answer(Answer::Done))
            }
            Pending::Get(path) => {
                let bytes = read(reply).map_err(|why| format!("getting {path} failed: {why}"))?;
                log.push(Targeted::Get {
                    path: path.clone(),
                    got: reference(&bytes),
                });
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{path} is not UTF-8 text: get only text"))?;
                Ok(Next::Answer(Answer::Text(text)))
            }
            Pending::Directory(run, slot) => {
                done(reply)
                    .map_err(|why| format!("making {} failed: {why}", command_dir(run.command)))?;
                self.prepare(run, slot)
            }
            Pending::Input(run, input) => {
                done(reply).map_err(|why| format!("staging the command's stdin failed: {why}"))?;
                Ok(self.start(run, Some(input)))
            }
            Pending::Start(run, stdin) => {
                done(reply).map_err(|why| format!("the command didn't start: {why}"))?;
                log.push(Targeted::Run {
                    command: run.command,
                    argv: run.argv,
                    stdin,
                });
                Ok(Next::Wait(Pending::Exit {
                    command: run.command,
                    capture: run.capture,
                }))
            }
            Pending::Exit { command, capture } => exited(self.shared, command, capture, reply, log),
            Pending::Logs { command, status } => {
                if let Reply::Failed(reason) = reply {
                    log.push(Targeted::IncompleteLog { command, reason });
                }
                status.map(|()| Next::Answer(Answer::Done))
            }
            Pending::Capture(command) => captured(command, reply),
        }
    }
}

fn file(path: &AbsolutePath) -> Result<(AbsolutePath, RelativePath), String> {
    path.split_last()
        .ok_or_else(|| "`/` is the sandbox's root: name a file's path".to_owned())
}

fn captured(command: u64, reply: Reply) -> Result<Next, String> {
    let bytes = read(reply)?;
    if bytes.len() as u64 > RESULT_MAX_BYTES {
        return Err(format!(
            "command {command}'s stdout exceeds the capture limit of {RESULT_MAX_BYTES} bytes"
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("command {command}'s stdout is not UTF-8 text"))?;
    Ok(Next::Answer(Answer::Text(text)))
}

fn exited(
    shared: Option<JobId>,
    command: u64,
    capture: bool,
    reply: Reply,
    log: &mut Vec<Targeted>,
) -> Result<Next, String> {
    let status = match reply {
        Reply::Exited(status) => status,
        Reply::Failed(why) => return Err(why),
        _ => unreachable!("a started command waits for its exit"),
    };
    log.push(Targeted::Ended {
        command,
        end: CommandEnd::Exited(status),
    });
    // Always collect the logs. Only a successful capture needs
    // their contents before the body can continue.
    let logs = |status| Pending::Logs { command, status };
    let after = match (capture, status) {
        (false, _) => logs(Ok(())),
        (true, ExitStatus::Code(0)) => Pending::Capture(command),
        (true, ExitStatus::Code(code)) => {
            logs(Err(format!("command {command} exited with code {code}")))
        }
        (true, ExitStatus::Signal(signal)) => {
            logs(Err(format!("command {command} ended by signal {signal}")))
        }
    };
    let collect = output(shared, command, matches!(after, Pending::Capture(_)));
    Ok(Next::Send(Command::Collect(collect), after))
}

fn output_path(shared: Option<JobId>, command: u64) -> AbsolutePath {
    let base = match shared {
        Some(job) => pumpkin_dir()
            .join(&const { RelativePath::from_static("jobs") })
            .join(&RelativePath::from(job.0)),
        None => pumpkin_dir(),
    };
    base.join(&command_dir(command))
}

pub(super) fn output(shared: Option<JobId>, command: u64, capture: bool) -> Collection {
    Collection {
        path: output_path(shared, command),
        into: command_dir(command),
        limits: PUMPKIN,
        read: capture.then_some(STDOUT),
    }
}

fn done(reply: Reply) -> Result<(), String> {
    match reply {
        Reply::Done => Ok(()),
        Reply::Failed(why) => Err(why),
        _ => unreachable!("puts and starts require confirmation"),
    }
}

fn read(reply: Reply) -> Result<Vec<u8>, String> {
    match reply {
        Reply::Collected(Some(bytes)) => Ok(bytes),
        Reply::Collected(None) => Err("the collection omitted the requested file".to_owned()),
        Reply::Failed(why) => Err(why),
        _ => unreachable!("this collection requested the contents of a file"),
    }
}

fn loaded(reply: Reply) -> Result<Bytes, String> {
    match reply {
        Reply::Loaded(data) => data,
        _ => Err("unexpected input read result".into()),
    }
}

fn runner(grant: schema::ir::Name, op: SessionOp, operation: Operation) -> Next {
    Next::Session(decision::Request::Session { grant, op }, operation)
}

fn runner_answer(operation: Operation, reply: Reply) -> Result<Next, String> {
    let Reply::Session(result) = reply else {
        return Err("runner did not return a session receipt".into());
    };
    let status = result?;
    let answer = match operation {
        Operation::Open => Answer::Lease(status.lease),
        Operation::Close => Answer::Done,
        Operation::Copy => {
            crate::body::copied(status)?;
            Answer::Done
        }
        Operation::Run => Answer::Output(crate::body::output(status)?),
    };
    Ok(Next::Answer(answer))
}
