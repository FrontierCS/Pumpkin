//! Each complete line of `log.jsonl` records one observation. The supervisor
//! orders entries by append time and retains each event's observation time.
//! A decision's actions can run only after its batch has been synced.

use std::mem;
use std::num::NonZeroU64;
use std::time::Duration;

use decision::{Action, Caller, Event, JobId, Outcome, PayloadRef, Request};
use gateway::RefusedOp;
use provider::{AssetDigest, Phase, UnixTime};
use route::{Answer, Usage};
use schema::ir::{AbsolutePath, Api, Argv, Container, GpuModel, ModelName, Name};
use schema::sandbox::op::{CommandEnd, OpReply, SessionOp};
use schema::workflow::{AgentId, TargetId, Workflow};
use serde::Deserialize;
use serde_json::{Value, json};

use super::sandbox::Deleted;
use super::{Stopped, failed_also};

pub(super) mod outcome;
#[cfg(all(target_os = "linux", feature = "live"))]
mod read;
mod values;
mod writer;

#[cfg(all(target_os = "linux", feature = "live"))]
pub use read::*;
use values::Shown;
pub use values::{CallerName, Direction};
#[cfg(all(target_os = "linux", feature = "live"))]
pub(super) use writer::Log;
pub(super) use writer::{Append, Encoder, Failure, Sink, Storage};

#[derive(Clone, Copy, Default)]
struct Cursor {
    size: u64,
    lines: u64,
}

impl<S: Storage> Encoder<S> {
    pub(super) fn start(
        &mut self,
        workflow: &Workflow,
        unix: UnixTime,
        hard_end: Duration,
        actions: &[Action],
    ) -> Result<(), String> {
        let event = json!({
            "kind": "run_started",
            "unix_ns": nanos(unix.since_epoch()),
            "hard_end_ns": nanos(hard_end),
        });
        self.decided(workflow, Duration::ZERO, event, actions, false)?;
        for AssetPublished {
            provider,
            digest,
            fetched,
            took,
        } in mem::take(&mut self.published)
        {
            self.told(json!({
                "kind": "asset_published",
                "provider": provider,
                "digest": digest.to_string(),
                "fetched": fetched,
                "took_ns": nanos(took),
            }))?;
        }
        Ok(())
    }

    pub(super) fn event(
        &mut self,
        workflow: &Workflow,
        observed: Duration,
        event: &Event,
        jobs: &crate::turn::Results,
        actions: &[Action],
        delivers_receipt: bool,
    ) -> Result<(), String> {
        self.decided(
            workflow,
            observed,
            event_json(event, jobs)?,
            actions,
            delivers_receipt,
        )
    }

    pub(super) fn refused(&mut self, caller: Caller, refused: &RefusedOp) -> Result<(), String> {
        let mut request = json!(refused.call());
        let (size, over) = (refused.size(), refused.payload_limit().bytes());
        request["payload"] = json!({ "size": size, "over": over });
        let event = json!({
            "kind": "op_refused",
            "caller": CallerName::from(caller),
            "request": request,
            "message": refused.message(),
        });
        self.told(event)?;
        // The refusal is sent next, an act that no action lists.
        self.sync()
    }

    fn model_answered(
        &mut self,
        (caller, request): (Caller, u64),
        answered: ModelAnswer,
    ) -> Result<(), String> {
        let mut event = json!({
            "kind": "model_answered",
            "caller": CallerName::from(caller),
            "request": request,
        });
        if let Some((upstream, api)) = answered.taken {
            event["upstream"] = Value::String(upstream.into());
            event["api"] = json!(api);
        }
        let status = record_answer(&mut event, answered.answer);
        event["upstream_status"] = json!(status);
        // With no upstream response the captured bytes belong to the route's refusal.
        if status.is_some()
            && let Some((first_byte, first_token)) = answered.first
        {
            event["first_byte_ns"] = json!(nanos(first_byte));
            if let Some(first_token) = first_token {
                event["first_token_ns"] = json!(nanos(first_token));
            }
        }
        event["kept"] = answered.kept;
        self.observed(answered.ended, event, Vec::new())
    }

    pub(super) fn drain(&mut self, entries: &mut Vec<Entry>) -> Result<(), String> {
        self.write_entries(entries.drain(..))
    }

    fn entry(&mut self, entry: Entry) -> Result<(), String> {
        let (at, event) = match entry {
            Entry::Note(note) => return self.note(&note),
            Entry::AgentCollected(id) => return self.told(agent_event("agent_collected", id)),
            Entry::Gpus(sandbox, gpus) => {
                return self
                    .told(json!({ "kind": "sandbox_gpus", "sandbox": sandbox, "gpus": gpus }));
            }
            Entry::Deleted(Deleted {
                sandbox,
                provider,
                id,
            }) => {
                return self.told(json!({
                    "kind": "sandbox_deleted", "sandbox": sandbox,
                    "provider": provider, "id": id.as_str(),
                }));
            }
            Entry::AgentLaunched(id, at) => (at, agent_event("agent_started", id)),
            Entry::SharedStarted { target, at } => (
                at,
                json!({ "kind": "shared_started", "shared": target.role().index() }),
            ),
            Entry::ModelRequestStarted((caller, request), at) => (
                at,
                json!({
                    "kind": "model_request_started",
                    "caller": CallerName::from(caller),
                    "request": request,
                }),
            ),
            Entry::ModelAnswered(request, answered) => {
                return self.model_answered(request, *answered);
            }
            Entry::Created {
                sandbox,
                began,
                phases,
                at,
            } => {
                let mut event = json!({
                    "kind": "sandbox_created", "sandbox": sandbox, "began_ns": nanos(began),
                });
                if !phases.is_empty() {
                    event["phases"] = phases_json(began, &phases);
                }
                (at, event)
            }
            Entry::Met { sandbox, at } => {
                (at, json!({ "kind": "sandbox_met", "sandbox": sandbox }))
            }
            Entry::ContainerMet {
                sandbox,
                container,
                at,
            } => (
                at,
                json!({ "kind": "container_met", "sandbox": sandbox, "container": container }),
            ),
            Entry::Target(job, targeted, at) => return targeted.write(self, job, at),
        };
        self.observed(at, event, Vec::new())
    }

    fn decided(
        &mut self,
        workflow: &Workflow,
        observed: Duration,
        event: Value,
        actions: &[Action],
        delivers_receipt: bool,
    ) -> Result<(), String> {
        let actions: Vec<Value> = actions
            .iter()
            .map(|action| action_json(workflow, action))
            .collect();
        // A line whose actions the runtime carries out next lasts before it does.
        let leads = delivers_receipt || !actions.is_empty();
        self.observed(observed, event, actions)?;
        if leads { self.sync() } else { Ok(()) }
    }

    fn observed(
        &mut self,
        observed: Duration,
        event: Value,
        actions: Vec<Value>,
    ) -> Result<(), String> {
        let mut record = json!({ "observed_ns": nanos(observed) });
        record["actions"] = Value::Array(actions);
        record["event"] = event;
        self.append(record)
    }

    fn told(&mut self, event: Value) -> Result<(), String> {
        let mut record = json!({ "actions": [] });
        record["event"] = event;
        self.append(record)
    }

    fn note(&mut self, note: &str) -> Result<(), String> {
        self.append(json!({ "note": note }))
    }

    pub(super) fn finish<T>(
        &mut self,
        mut outcome: Result<T, Stopped>,
        logged: Vec<Entry>,
        sync: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<T, Stopped> {
        if let Err(interrupted @ Stopped::Interrupted(_)) = &outcome {
            let noted = self.note(&format!("the run {interrupted}"));
            outcome = failed_also(outcome, noted);
        }
        if !self.incomplete() {
            outcome = failed_also(outcome, self.write_entries(logged));
        }
        if let Err(failed @ Stopped::Failed(_)) = &outcome
            && !self.incomplete()
        {
            let noted = self.note(&format!("the run {failed}"));
            outcome = failed_also(outcome, noted);
        }
        // Sync even lines that triggered no action before writing the final report.
        failed_also(outcome, sync(self))
    }

    fn write_entries(&mut self, logged: impl IntoIterator<Item = Entry>) -> Result<(), String> {
        for entry in logged {
            self.entry(entry)?;
        }
        Ok(())
    }
}

pub(super) struct AssetPublished {
    pub(super) provider: Name,
    pub(super) digest: AssetDigest,
    pub(super) fetched: bool,
    pub(super) took: Duration,
}

pub(super) enum Entry {
    Note(String),
    /// The agent's sandbox frozen and what it left collected, as `agent_collected`: the run is
    /// done with it.
    AgentCollected(AgentId),
    AgentLaunched(AgentId, Duration),
    SharedStarted {
        target: TargetId,
        at: Duration,
    },
    /// A model request going upstream, at a time, as `model_request_started`; a request that the
    /// route refuses itself never goes upstream, and has none.
    ModelRequestStarted((Caller, u64), Duration),
    ModelAnswered((Caller, u64), Box<ModelAnswer>),
    /// A sandbox's create that returned, as `sandbox_created`, observed as it returned: the
    /// sandbox's name in the run, and when the create began, as `began_ns`. Its `phases` are those
    /// that its provider timed, if any.
    Created {
        sandbox: Name,
        began: Duration,
        phases: Vec<Phase>,
        at: Duration,
    },
    /// A sandbox whose every container met the gateway, as `sandbox_met`, observed as the last
    /// of them met.
    Met {
        sandbox: Name,
        at: Duration,
    },
    /// A container that met the gateway, in a sandbox that holds companions, as `container_met`,
    /// observed as it met. It is a kind of its own, as a reader that knows only `sandbox_met`
    /// would take a container's meeting for its sandbox's.
    ContainerMet {
        sandbox: Name,
        container: Container,
        at: Duration,
    },
    /// The GPUs that a sandbox's `sandboxd` saw as it started, as `sandbox_gpus`: the sandbox's
    /// name in the run, and each GPU's model as `nvidia-smi` names it. A sandbox whose `sandboxd`
    /// saw none, or couldn't tell, has none.
    Gpus(Name, Vec<GpuModel>),
    /// A sandbox's delete, which ended it, as `sandbox_deleted`: its name in the run, `agent`,
    /// `job-<n>` or `lease-<n>`, or null for one that no start of the run recorded, which the run's
    /// end found left; and its provider and id. Every sandbox's end is one, on every path, a stop
    /// short of the core's end included, after which the log keeps the notes and deletes of the
    /// run's children, but no event of theirs.
    Deleted(Deleted),
    /// What a job function's body asked of its call's target, job `job`'s, at a time.
    Target(JobId, Targeted, Duration),
}

/// What a body asked of its target, as the log's `target_put`, `target_run`, `command_ended` and
/// `target_get` hold it.
pub(super) enum Targeted {
    /// The call's payload is now at `path` in the target; `put` names it by its size and digest.
    Put {
        path: AbsolutePath,
        put: PayloadRef,
    },
    /// A command has started, the body's `command`th, whose output the job's `log/<command>`
    /// holds once it exits.
    Run {
        command: u64,
        argv: Argv,
        stdin: Option<PayloadRef>,
    },
    /// The body's `command`th command exited, as `end` says; one that its call's end cut short
    /// has none.
    Ended {
        command: u64,
        end: CommandEnd,
    },
    IncompleteLog {
        command: u64,
        reason: String,
    },
    /// The body got the file at `path`, which `got` names by its size and digest.
    Get {
        path: AbsolutePath,
        got: PayloadRef,
    },
}

impl Targeted {
    fn write(
        self,
        log: &mut Encoder<impl Storage>,
        job: JobId,
        at: Duration,
    ) -> Result<(), String> {
        let mut event = match self {
            Self::IncompleteLog { command, reason } => {
                return log.note(&format!(
                    "job {}'s command {command} log is incomplete: {reason}",
                    job.0
                ));
            }
            Self::Put { path, put } => json!({
                "kind": "target_put", "path": path, "digest": put.digest, "bytes": put.size,
            }),
            Self::Get { path, got } => json!({
                "kind": "target_get", "path": path, "digest": got.digest, "bytes": got.size,
            }),
            Self::Run {
                command,
                argv,
                stdin,
            } => {
                let mut run = json!({ "kind": "target_run", "command": command, "argv": argv });
                if let Some(stdin) = stdin {
                    run["stdin"] = json!(stdin);
                }
                run
            }
            Self::Ended { command, end } => json!({
                "kind": "command_ended", "command": command, "end": end,
            }),
        };
        event["job"] = json!(job);
        log.observed(at, event, Vec::new())
    }
}

pub(super) struct ModelAnswer {
    /// The name and API of the upstream entry that took the request, if one did, even if the route
    /// barred the request itself and never sent it upstream.
    pub(super) taken: Option<(Name, Api)>,
    pub(super) answer: Answer,
    pub(super) kept: Value,
    /// When the response's first bytes came and, if its stream's output began, when that did;
    /// `None` if no byte came.
    pub(super) first: Option<(Duration, Option<Duration>)>,
    /// When the answer ended.
    pub(super) ended: Duration,
}

fn record_answer(event: &mut Value, answer: Answer) -> Option<u16> {
    let mut asked = |model: ModelName, stream: bool, id: Option<String>| {
        event["model"] = Value::String(model.into());
        event["stream"] = Value::Bool(stream);
        if let Some(id) = id {
            event["request_id"] = Value::String(id);
        }
    };
    match answer {
        Answer::Forwarded {
            cut,
            model,
            stream,
            status,
            request_id,
            usage,
            failed,
        } => {
            asked(model, stream, request_id);
            if let Some(usage) = usage {
                event["usage"] = usage_json(&usage);
            }
            if let Some(failed) = failed {
                event["failed"] = match failed.code() {
                    Some(code) => json!({ "code": code }),
                    None => json!({}),
                };
            }
            event["answer"] = match cut {
                None => json!({ "kind": "forwarded" }),
                Some(reason) => json!({ "kind": "cut", "reason": reason }),
            };
            Some(status)
        }
        Answer::Refused {
            cut,
            model,
            stream,
            upstream_status,
            request_id,
            status,
            message,
            ..
        } => {
            asked(model, stream, request_id);
            let mut refused = json!({ "kind": "refused", "status": status });
            refused["message"] = Value::String(message);
            if let Some(cut) = cut {
                refused["cut"] = json!(cut);
            }
            event["answer"] = refused;
            upstream_status
        }
        Answer::Barred {
            bar,
            status,
            message,
        } => {
            event["answer"] = json!({ "kind": "barred", "bar": bar, "status": status });
            event["answer"]["message"] = Value::String(message);
            None
        }
        Answer::Abandoned { model, stream } => {
            asked(model, stream, None);
            event["answer"] = json!({ "kind": "abandoned" });
            None
        }
    }
}

/// A response's usage: `input_tokens` and `output_tokens`, and `cached_tokens`,
/// `cache_write_tokens` and `reasoning_tokens` if it reported them.
fn usage_json(usage: &Usage) -> Value {
    let Usage {
        input_tokens,
        output_tokens,
        cached_tokens,
        cache_write_tokens,
        reasoning_tokens,
    } = usage;
    let mut json = json!({ "input_tokens": input_tokens, "output_tokens": output_tokens });
    if let Some(cached) = cached_tokens {
        json["cached_tokens"] = json!(cached);
    }
    if let Some(written) = cache_write_tokens {
        json["cache_write_tokens"] = json!(written);
    }
    if let Some(reasoning) = reasoning_tokens {
        json["reasoning_tokens"] = json!(reasoning);
    }
    json
}

/// The `phases` of a create that began at `began`, each as `name`, `began_ns`, a time since the
/// run started, and `took_ns`.
fn phases_json(began: Duration, phases: &[Phase]) -> Value {
    let phases = phases.iter().map(|phase| {
        let Phase {
            name,
            began: after,
            took,
        } = phase;
        let began = nanos(began.saturating_add(*after));
        json!({ "name": name, "began_ns": began, "took_ns": nanos(*took) })
    });
    Value::Array(phases.collect())
}

/// `duration` as the log gives times and durations: its whole nanoseconds, as decimal digits, at
/// most `u64::MAX`.
pub(super) fn nanos(duration: Duration) -> String {
    // A decimal string, since a reader that reads JSON numbers as doubles rounds integers past
    // 2^53, and a time since the Unix epoch in nanoseconds is past 2^53.
    u64::try_from(duration.as_nanos())
        .unwrap_or(u64::MAX)
        .to_string()
}

fn agent_event(kind: &str, agent: AgentId) -> Value {
    json!({"kind": kind, "caller": CallerName::Agent(agent.role().index())})
}

fn event_json(event: &Event, jobs: &crate::turn::Results) -> Result<Value, String> {
    Ok(match event {
        Event::WorkStarted => json!({ "kind": "work_started" }),
        Event::AgentTornDown { agent } => agent_event("agent_torn_down", *agent),
        Event::AgentExited { agent, status } => {
            let mut event = agent_event("agent_exited", *agent);
            event["status"] = json!(status);
            event
        }
        Event::AgentFailed { agent, reason } => {
            let mut event = agent_event("agent_failed", *agent);
            event["reason"] = json!(reason);
            event
        }
        Event::SharedFailed { target, reason } => json!({
            "kind": "shared_failed", "shared": target.role().index(), "reason": reason,
        }),
        Event::SharedTornDown { target } => {
            json!({ "kind": "shared_torn_down", "shared": target.role().index() })
        }
        Event::OpArrived {
            op,
            caller,
            request,
        } => json!({
            "kind": "op_arrived", "op": op, "caller": CallerName::from(*caller),
            "request": request_json(request),
        }),
        Event::CallStarted { job } => json!({ "kind": "call_started", "job": job }),
        Event::CallTimedOut { job } => json!({ "kind": "call_timed_out", "job": job }),
        Event::CallTornDown { job } => json!({ "kind": "call_torn_down", "job": job }),
        Event::CallReturned {
            job,
            model_requests_over_budget,
        } => {
            let result = jobs
                .get(*job)
                .ok_or_else(|| format!("job {} returned without a result", job.0))?;
            call_end(*job, Ok(result), *model_requests_over_budget)
        }
        Event::CallFailed {
            job,
            reason,
            model_requests_over_budget,
        } => call_end(*job, Err(reason), *model_requests_over_budget),
        Event::LeaseReady { lease } => json!({ "kind": "lease_ready", "lease": lease }),
        // The command's output files in the record hold stdout and stderr.
        Event::CommandEnded {
            lease,
            command,
            end,
            stdout: _,
            stderr: _,
        } => json!({
            "kind": "command_ended", "lease": lease, "command": command, "end": end,
        }),
        Event::TransferEnded {
            lease,
            transfer,
            end,
        } => json!({
            "kind": "transfer_ended", "lease": lease, "transfer": transfer, "end": end,
        }),
        Event::LeaseEnded { lease } => json!({ "kind": "lease_ended", "lease": lease }),
        Event::LeaseFailed { lease, reason } => {
            json!({ "kind": "lease_failed", "lease": lease, "reason": reason })
        }
        Event::Tick => json!({ "kind": "tick" }),
    })
}

fn call_end(
    job: JobId,
    result: Result<&decision::CallResult, &str>,
    over: Option<NonZeroU64>,
) -> Value {
    let mut event = match result {
        Ok(result) => {
            let shown = result
                .values()
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }));
            let mut event = json!({"kind": "call_returned", "job": job});
            event["returned"] = Value::Array(shown.collect());
            event
        }
        Err(reason) => json!({ "kind": "call_failed", "job": job, "reason": reason }),
    };
    if let Some(count) = over {
        event["model_requests_over_budget"] = json!(count);
    }
    event
}

fn request_json(request: &Request) -> Value {
    match request {
        Request::Ops => json!({ "kind": "ops" }),
        Request::Call {
            function,
            payload,
            arguments,
        } => {
            let mut call = json!({
                "kind": "call",
                "grant": function.as_str(),
                "payload": payload,
            });
            if !arguments.is_empty() {
                call["arguments"] = json!(arguments);
            }
            call
        }
        // A decimal string, as a time is, since the agent may give any number, past 2^53 too.
        Request::Status { job } => json!({ "kind": "status", "job": job.to_string() }),
        Request::Session { grant, op } => session_json(grant, op),
    }
}

fn session_json(grant: &Name, op: &SessionOp) -> Value {
    let grant = grant.as_str();
    match op {
        SessionOp::Open { instance_seconds } => json!({
            "kind": "lease_open",
            "grant": grant,
            "instance_seconds": instance_seconds,
        }),
        SessionOp::Run {
            lease,
            container,
            argv,
            timeout_seconds,
        } => in_container(
            json!({
                "kind": "lease_run",
                "grant": grant,
                "lease": lease,
                "argv": argv,
                "timeout_seconds": timeout_seconds,
            }),
            container,
        ),
        SessionOp::Put {
            lease,
            container,
            tree,
            to,
            replace,
        } => in_container(
            json!({
                "kind": "lease_put",
                "grant": grant,
                "lease": lease,
                "tree": tree,
                "to": to,
                "replace": replace,
            }),
            container,
        ),
        SessionOp::Get {
            lease,
            container,
            from,
            to,
        } => in_container(
            json!({
                "kind": "lease_get",
                "grant": grant,
                "lease": lease,
                "from": from,
                "to": to,
            }),
            container,
        ),
        SessionOp::Status { lease } => {
            json!({ "kind": "lease_status", "grant": grant, "lease": lease })
        }
        SessionOp::Close { lease } => {
            json!({ "kind": "lease_close", "grant": grant, "lease": lease })
        }
    }
}

/// `request`, a lease's command or copy, with its `container`, which it leaves out for `main`, as
/// the op does ([`SessionOp::Run`]).
fn in_container(mut request: Value, container: &Container) -> Value {
    match container {
        Container::Main => {}
        Container::Companion(name) => request["container"] = json!(name),
    }
    request
}

fn reply_json(reply: &OpReply<JobId>) -> Value {
    // The job and lease events already record the state a poll returns.
    let reply = match reply {
        OpReply::Status(_) => json!({ "kind": "status" }),
        OpReply::LeaseStatus(_) => json!({ "kind": "lease_status" }),
        OpReply::Ops(_) | OpReply::Call(_) | OpReply::Lease(_) | OpReply::Refused { .. } => {
            json!(reply)
        }
    };
    let mut action = json!({ "kind": "reply" });
    action["reply"] = reply;
    action
}

fn transfer_direction(direction: &decision::Direction) -> Direction {
    match direction {
        decision::Direction::Put { replace: true, .. } => Direction::Replace,
        decision::Direction::Put { replace: false, .. } => Direction::Put,
        decision::Direction::Get { .. } => Direction::Get,
    }
}

fn final_call_json(
    workflow: &Workflow,
    job: JobId,
    selections: &[(AgentId, Option<PayloadRef>)],
    timeout: Duration,
) -> Value {
    let selections = selections.iter().map(|(agent, selection)| {
        json!({ "role": workflow.sandbox(agent.role()).name, "selection": selection })
    });
    let mut call = json!({
        "kind": "start_final_call", "job": job, "timeout_ns": nanos(timeout),
    });
    call["selections"] = Value::Array(selections.collect());
    call
}

fn action_json(workflow: &Workflow, action: &Action) -> Value {
    match action {
        Action::StartAgents => json!({ "kind": "start_agents" }),
        Action::Reply { op: _, reply } => reply_json(reply),
        Action::StartCall {
            job,
            function,
            payload,
            // The call's request holds them, as its caller gave them.
            arguments: _,
            timeout,
        } => {
            let grant = workflow.job_function(*function);
            json!({
                "kind": "start_call", "job": job, "grant": grant.name,
                "caller": CallerName::Agent(grant.holder.role().index()),
                "payload": payload, "timeout_ns": nanos(*timeout),
            })
        }
        Action::StartFinalCall {
            job,
            selections,
            timeout,
        } => final_call_json(workflow, *job, selections, *timeout),
        Action::StopCall { job } => json!({ "kind": "stop_call", "job": job }),
        // The open reply records the lease's life. The requests hold command
        // arguments and the containers selected for commands and transfers.
        Action::StartLease {
            lease,
            holder,
            grant,
            instance,
            start_by,
            life: _,
        } => json!({
            "kind": "start_lease", "lease": lease, "holder": CallerName::from(*holder),
            "grant": workflow.session(*grant).name.as_str(), "instance": instance,
            "start_by_ns": nanos(*start_by),
        }),
        Action::RunCommand {
            lease,
            command,
            container: _,
            argv: _,
            timeout,
        } => json!({
            "kind": "run_command", "lease": lease, "command": command, "timeout_ns": timeout.map(nanos),
        }),
        Action::Transfer {
            lease,
            holder: _,
            transfer,
            container: _,
            direction,
            max_bytes,
        } => json!({
            "kind": "transfer", "lease": lease, "transfer": transfer,
            "direction": transfer_direction(direction), "max_bytes": max_bytes,
        }),
        Action::CloseLease { lease } => json!({ "kind": "close_lease", "lease": lease }),
        Action::TearDownAgent { agent } => agent_event("tear_down_agent", *agent),
        Action::TearDownShared { target } => {
            json!({ "kind": "tear_down_shared", "shared": target.role().index() })
        }
        // `outcome.json` holds the outcome.
        Action::Finish { outcome: _ } => json!({ "kind": "finish" }),
        Action::Abandon => json!({ "kind": "abandon" }),
    }
}

/// How a run ended, for `outcome.json`, in the form of [`outcome::Ended`].
pub(super) fn outcome_json(workflow: &Workflow, ended: Result<&Outcome, &Stopped>) -> Value {
    json!(outcome::Ended::of(workflow, ended))
}

/// The values that `returned`, a body's return as the log's `call_returned` holds it,
/// gives, each by its name, in order.
///
/// # Errors
///
/// Fails if `returned` is not an array of objects that each hold a `name`, a [`Name`], and a
/// `value`.
pub fn returned_values(returned: &Value) -> Result<Vec<(Name, Value)>, serde_json::Error> {
    let values = Vec::<Shown>::deserialize(returned)?;
    Ok(values
        .into_iter()
        .map(|shown| (shown.name, shown.value))
        .collect())
}
