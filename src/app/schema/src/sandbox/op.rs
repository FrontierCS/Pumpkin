//! Ops: the calls a caller in a sandbox makes to the session's owner, and the owner's replies.

mod guide;

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ExitStatus;
use crate::frame;
use crate::ir::{self, AbsolutePath, Argument, Argv, CompanionName, Container, Name, Resources};

/// The most bytes of why a transfer failed, and of why a runner failed, that a lease's status
/// gives ([`LeaseStatusReply`]).
pub const REASON_BYTES: usize = 3 << 10;

/// The most bytes that the end of a command's standard output, and of its standard error, take in
/// a lease's status as JSON writes them, escapes included ([`output_tail`]).
// A lease's status holds a runner's failure, and a command's two output tails or a transfer's
// failure. JSON writes each byte of a reason in at most 6, as `\u0000`, and the rest of the frame's
// message is under 4 KiB, so the tails take what the frame leaves: 64 KiB - 4 KiB - 6 * 3 KiB =
// 2 * 21 KiB. A transfer's failure takes no more than the two tails would.
pub const OUTPUT_TAIL_BYTES: usize = 21 << 10;

const _: () = assert!(6 * REASON_BYTES <= 2 * OUTPUT_TAIL_BYTES);
const _: () =
    assert!((4 << 10) + 6 * REASON_BYTES + 2 * OUTPUT_TAIL_BYTES <= frame::MAX_MESSAGE_BYTES);

/// The longest end of `output`, a command's, whose JSON string takes at most
/// [`OUTPUT_TAIL_BYTES`], as UTF-8 with each invalid sequence replaced.
pub fn output_tail(output: &[u8]) -> String {
    // Each byte takes at least one in JSON, so no more than this many can fit.
    let output = &output[output.len().saturating_sub(OUTPUT_TAIL_BYTES)..];
    let text = String::from_utf8_lossy(output);
    let mut taken = 0;
    let mut start = text.len();
    for (index, char) in text.char_indices().rev() {
        taken += match char {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            other => other.len_utf8(),
        };
        if taken > OUTPUT_TAIL_BYTES {
            break;
        }
        start = index;
    }
    text[start..].to_owned()
}

/// What an op asks of the session's owner, which decides whether the sandbox may ask it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpCall {
    /// Asks for the caller's limits: the time left to work, its resources and the grants it holds.
    Ops,
    /// Calls the function of the grant named `grant` that the caller's role holds, with the op's
    /// payload, and `arguments`, the texts of its caller's arguments by name.
    Call {
        grant: Name,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        arguments: BTreeMap<Name, String>,
    },
    /// Asks how job `job`, which an earlier call of a job function started, is doing.
    Status { job: u64 },
    /// Calls `op`, one of the functions of the session named `grant` that the caller's role holds.
    Session { grant: Name, op: SessionOp },
}

/// One of a session's functions, over the session's leases, each of which is named by the number
/// that the session's `open` returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionOp {
    /// Opens a lease: a runner, which starts in the background, and lasts `instance_seconds` from
    /// when it is ready, if given, which is at most the session's own; without one, the session's.
    Open {
        instance_seconds: Option<NonZeroU64>,
    },
    /// Runs `argv` in `container` of lease `lease`'s runner, once it is ready and runs no other
    /// command, killing it once it has run for `timeout_seconds`, if given, which is at most what
    /// the lease has left; without one, it may run until the lease ends.
    ///
    /// A lease runs one command or transfer at a time, in whichever of its containers. Its status
    /// gives the one that it ran last ([`LeaseStatusReply::last`]).
    Run {
        lease: u64,
        /// One that the runner holds. Absent, `main`.
        #[serde(default, skip_serializing_if = "is_main")]
        container: Container,
        argv: Argv,
        timeout_seconds: Option<NonZeroU64>,
    },
    /// Copies the tree in the caller's directory `tree` to `to` in `container` of lease `lease`'s
    /// runner, as [`SessionOp::Run`] runs a command: the tree's root becomes `to`, which must not
    /// exist, or, if `replace`, which is removed first, whatever it is.
    Put {
        lease: u64,
        /// As [`SessionOp::Run`]'s.
        #[serde(default, skip_serializing_if = "is_main")]
        container: Container,
        tree: AbsolutePath,
        to: AbsolutePath,
        replace: bool,
    },
    /// Copies the tree at `from` in `container` of lease `lease`'s runner to `to` in the caller's
    /// sandbox, as [`SessionOp::Put`] copies one the other way.
    Get {
        lease: u64,
        /// As [`SessionOp::Run`]'s.
        #[serde(default, skip_serializing_if = "is_main")]
        container: Container,
        from: AbsolutePath,
        to: AbsolutePath,
    },
    /// Asks how lease `lease` is doing.
    Status { lease: u64 },
    /// Closes lease `lease`, ending its runner with whatever runs in it.
    Close { lease: u64 },
}

// `main` is the container of every op whose runner has no companions, so a message leaves it out.
fn is_main(container: &Container) -> bool {
    *container == Container::Main
}

impl OpCall {
    /// Whether the call takes a payload ([`FromSandbox::Op`](super::FromSandbox::Op)): a function's
    /// call does, and no other call.
    pub fn takes_payload(&self) -> bool {
        match self {
            Self::Call { .. } => true,
            Self::Ops | Self::Status { .. } | Self::Session { .. } => false,
        }
    }
}

/// The owner's answer to an op: the reply for the op's kind, or a refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum OpReply {
    /// The reply to `sandboxctl ops`.
    Ops(OpsReply),
    /// The reply to a call of a job function or an output grant.
    Call(CallReply),
    /// The reply to `sandboxctl status`.
    Status(StatusReply),
    /// The reply to a session's `open`, `run`, `put`, `get` and `close`.
    Lease(LeaseReply),
    /// The reply to a session's `status`.
    LeaseStatus(LeaseStatusReply),
    /// The owner refused the op, and did nothing, for the reason given.
    Refused {
        /// The reason.
        message: String,
        /// True if the caller can retry this uncharged call once the current call ends.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        busy: bool,
    },
}

impl OpReply {
    /// Refuses the op without inviting the caller to retry.
    pub fn refused(message: String) -> Self {
        Self::Refused {
            message,
            busy: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpsReply {
    /// The caller's role.
    pub role: Name,
    /// The time left to work, in whole seconds rounded down: from when the op reached its owner, or
    /// later, until its caller's work ends.
    pub remaining_seconds: u64,
    /// The caller's CPU and memory limits: its role's.
    pub resources: Resources,
    /// The grants that the caller holds, each with its limits.
    pub grants: Vec<Grant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum CallReply {
    /// A job function replies with the job that runs the call, queued, which `status` follows.
    Job(JobReply),
    /// An output grant replies with what the call did with the caller's output.
    Output(OutputReply),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Receipt {
    /// The payload replaced the caller's output, and its work goes on.
    Stored,
    /// The caller's output is locked: its ops are refused from now on, and its work ends after its
    /// grace. A `submit` call's payload replaced the output first. A `finish` call saves nothing,
    /// so the output is the last one saved, or absent if there was none.
    Accepted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OutputReply {
    /// What the call did, under the name a completed job's status gives its result, so that
    /// `sandboxctl call --wait` prints what came back as `returned` for either kind of grant.
    pub returned: Receipt,
    /// The time left to work, in whole seconds rounded down: from when the op reached its owner, or
    /// later, until the deadline, or, once the call has ended the work, until the end of the grace
    /// to wind down, if that comes first.
    pub remaining_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Grant {
    /// A job function, with the limits that the workflow gives it.
    Job(JobFunction),
    /// A session, with the limits that the workflow gives it.
    Session(SessionGrant),
    /// An output grant, which saves or locks the caller's output.
    Output(OutputGrant),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct JobFunction {
    /// The public description of the call, its payload and its result, shown to its caller.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// The name that the caller calls it by.
    pub name: Name,
    /// As the workflow gives it.
    pub payload_max_bytes: NonZeroU64,
    /// As the workflow gives it, or `null` for no limit.
    pub calls: Option<NonZeroU64>,
    /// As the workflow gives it, or `null` for no limit.
    pub cumulative_seconds: Option<NonZeroU64>,
    /// As the workflow gives it.
    pub call_timeout_seconds: NonZeroU64,
    /// The parameters that the caller gives, by name, each as `--arg <name>=<value>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub arguments: BTreeMap<Name, Argument>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SessionGrant {
    /// The public description of the call, its payload and its result, shown to its caller.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// The name that the caller calls it by.
    pub name: Name,
    /// As the workflow gives it.
    pub instances: NonZeroU32,
    /// As the workflow gives it.
    pub instance_seconds: NonZeroU64,
    /// As the workflow gives it, or `null` for no limit.
    pub cumulative_seconds: Option<NonZeroU64>,
    /// As the workflow gives it, or `null` for no limit.
    pub commands: Option<NonZeroU64>,
    /// As the workflow gives it.
    pub transfer_bytes: NonZeroU64,
    /// The companions that each lease's runner holds beside `main`, which a command or a copy
    /// names as its `container`. Absent, none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub companions: Vec<CompanionName>,
    /// What it has left, as a lease opened now would have its own time whole.
    pub remaining: LeaseRemaining,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OutputGrant {
    /// The public description of the call and its payload, shown to its caller.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// The name that the caller calls it by.
    pub name: Name,
    /// What a call does, as the workflow gives it.
    pub mode: ir::OutputMode,
    /// The most bytes a payload may hold: the final call's limit, since the final call receives the
    /// output. It is 0 for `finish`, which takes no payload.
    pub payload_max_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct JobReply {
    /// The job's number, which `sandboxctl status` takes.
    pub job: u64,
    /// What the function has left now that the call counts against it.
    pub remaining: Remaining,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Remaining {
    /// The calls left, or `null` if the function doesn't limit them.
    pub calls: Option<u64>,
    /// The call time left, in whole seconds rounded down, or `null` if the function doesn't limit
    /// it.
    pub seconds: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StatusJson", into = "StatusJson")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct StatusReply {
    pub job: u64,
    pub state: JobState,
    pub remaining: Remaining,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Where a job is, with what came of it once it has ended. Its JSON form is the status's `state`,
/// with the fields of its variant beside it.
pub enum JobState {
    Queued,
    Running,
    Completed {
        returned: Returned,
        model_requests_over_budget: Option<NonZeroU64>,
    },
    Errored {
        failure: Failure,
        model_requests_over_budget: Option<NonZeroU64>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
/// What a body returned, by name, each with its value.
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Returned(Map<String, Value>);

impl FromIterator<(String, Value)> for Returned {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(fields: I) -> Self {
        Self(fields.into_iter().collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Failure {
    /// What went wrong.
    pub code: FailureCode,
    /// What happened, in a sentence.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum FailureCode {
    /// The call's body ran past its timeout.
    CallTimeout,
    /// The call's body failed before it returned.
    CallError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct LeaseReply {
    /// The lease's number, which the session's other functions take.
    pub lease: u64,
    /// What the lease and its session have left now that the op counts against them.
    pub remaining: LeaseRemaining,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Each time is in whole seconds, rounded down.
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct LeaseRemaining {
    /// How many more of the session's leases may be open now.
    pub instances: u32,
    /// The lease's own time left: all of it until its runner is ready, none once it has ended.
    pub instance_seconds: u64,
    /// The session's time left, which each of its leases open at once spends, or `null` if the
    /// session doesn't limit it.
    pub cumulative_seconds: Option<u64>,
    /// The session's commands left, a transfer counting as one, or `null` if the session doesn't
    /// limit them.
    pub commands: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// It goes to the lease's holder alone, since it carries the ends of its commands' output.
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct LeaseStatusReply {
    /// The lease's number.
    pub lease: u64,
    /// How it is doing.
    pub state: LeaseState,
    /// The time since it was opened, in whole seconds rounded down, its runner's start included.
    pub elapsed_seconds: u64,
    /// Of the time it has been charged for, from its runner's ready until its close, how long a
    /// command or transfer of its ran, in whole seconds rounded down.
    pub busy_seconds: u64,
    /// The rest of the time it has been charged for, likewise.
    pub idle_seconds: u64,
    /// Why its runner failed, as the run and its provider said it; `null` unless it has.
    pub failure: Option<String>,
    /// The last command or transfer it ran; `null` until it has run one.
    pub last: Option<Last>,
    /// What the lease and its session have left.
    pub remaining: LeaseRemaining,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Last {
    /// A program that it ran.
    Command(CommandStatus),
    /// A tree that it copied to or from its runner.
    Transfer(TransferStatus),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum LeaseState {
    /// Its runner is starting.
    Starting,
    /// Its runner is ready, and runs none of its commands.
    Ready,
    /// Its runner runs a command, or collects what the command wrote, or a tree moves to or from
    /// it.
    Running,
    /// It was closed, or its time ran out, and its runner is being removed, until which it holds
    /// its instance of its session's `instances`; then it is `closed` or `expired`.
    Closing,
    /// It was closed, as its holder asked or as its holder's work ended.
    Closed,
    /// Its time, or its session's, ran out.
    Expired,
    /// Its runner failed to start, as when its provider had no room, or failed as it ran: no fault
    /// of its holder's, which may open another.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CommandStatus {
    /// Its number among the lease's commands and transfers, from 0.
    pub command: u64,
    /// How it ended; `null` while it runs, and for one that ran when its lease ended.
    pub end: Option<CommandEnd>,
    /// The end of what it wrote to its standard output; empty until it has ended.
    pub stdout: String,
    /// The same of its standard error.
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TransferStatus {
    /// Its number among the lease's commands and transfers, from 0.
    pub transfer: u64,
    /// How it ended; `null` while it runs, and for one that ran when its lease ended.
    pub end: Option<TransferEnd>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum TransferEnd {
    /// The whole tree arrived at its destination.
    Moved {
        /// How many entries arrived, directories included.
        entries: u64,
        /// How many bytes of files arrived.
        bytes: u64,
    },
    /// It failed, or was cut short by its lease's end, for this reason: what of the tree
    /// arrived before then stays at its destination.
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum CommandEnd {
    /// It exited, or a signal killed it.
    Exited(ExitStatus),
    /// It ran past its timeout, and was killed.
    TimedOut,
    /// It didn't start, for the reason its standard error's end gives.
    Unstarted,
}

/// What `runner.run` returns to a body: how the command ended, and the end of each of its output
/// streams, as [`output_tail`] cuts it. The record keeps the streams whole.
#[derive(Debug, Serialize)]
pub struct RunnerOutput {
    pub end: CommandEnd,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct StatusJson {
    /// The job's number.
    job: u64,
    /// Where the job is.
    state: StateName,
    /// Once the body has returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    returned: Option<Returned>,
    /// Why the job gave no result, once it has ended without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
    /// Once the job has ended, how many of its target's model requests the route had barred for a
    /// spent budget by then, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_requests_over_budget: Option<NonZeroU64>,
    /// What its function has left.
    remaining: Remaining,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
enum StateName {
    /// Accepted; its body hasn't started.
    Queued,
    /// Its body is running, or has ended and its target is being cleaned up.
    Running,
    /// The body returned.
    Completed,
    /// The body didn't return.
    Errored,
}

impl TryFrom<StatusJson> for StatusReply {
    type Error = &'static str;

    fn try_from(json: StatusJson) -> Result<Self, Self::Error> {
        let StatusJson {
            job,
            state,
            returned,
            failure,
            model_requests_over_budget,
            remaining,
        } = json;
        let state = match (state, returned, failure, model_requests_over_budget) {
            (StateName::Queued, None, None, None) => JobState::Queued,
            (StateName::Running, None, None, None) => JobState::Running,
            (StateName::Completed, Some(returned), None, model_requests_over_budget) => {
                JobState::Completed {
                    returned,
                    model_requests_over_budget,
                }
            }
            (StateName::Errored, None, Some(failure), model_requests_over_budget) => {
                JobState::Errored {
                    failure,
                    model_requests_over_budget,
                }
            }
            (StateName::Queued | StateName::Running, None, None, Some(_)) => {
                return Err(
                    "a job that hasn't ended has no count of model requests over \
                            budget yet: give it no `model_requests_over_budget`",
                );
            }
            (StateName::Queued | StateName::Running, _, _, _) => {
                return Err("a job that hasn't ended has no result: give it neither \
                            `returned` nor `failure`");
            }
            (StateName::Completed, _, _, _) => {
                return Err("a completed job has a result: give it `returned`, and no `failure`");
            }
            (StateName::Errored, _, _, _) => {
                return Err("an errored job has no result: give it `failure`, and no `returned`");
            }
        };
        Ok(Self {
            job,
            state,
            remaining,
        })
    }
}

impl From<StatusReply> for StatusJson {
    fn from(reply: StatusReply) -> Self {
        let StatusReply {
            job,
            state,
            remaining,
        } = reply;
        let (state, returned, failure, model_requests_over_budget) = match state {
            JobState::Queued => (StateName::Queued, None, None, None),
            JobState::Running => (StateName::Running, None, None, None),
            JobState::Completed {
                returned,
                model_requests_over_budget,
            } => (
                StateName::Completed,
                Some(returned),
                None,
                model_requests_over_budget,
            ),
            JobState::Errored {
                failure,
                model_requests_over_budget,
            } => (
                StateName::Errored,
                None,
                Some(failure),
                model_requests_over_budget,
            ),
        };
        Self {
            job,
            state,
            returned,
            failure,
            model_requests_over_budget,
            remaining,
        }
    }
}
