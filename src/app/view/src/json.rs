//! The JSON that the view answers with for a run and its log: the forms of what `runtime` reads
//! from a record and of what [`super::talk`] folds from its log.

use std::collections::{BTreeMap, BTreeSet};
use std::iter;
use std::time::Duration;

use progress::{Listed, Row, ending};
use runtime::{
    CallerName, DriverUse, Ending, ModelUse, Progress, Readout, SandboxStart, StartPhase, Tokens,
};
use schema::ir::{CompanionName, Container};
use serde_json::{Value, json};
use voice::next;

use super::cancel::Offer;
use super::failure::{self, Failures};
use super::talk::Talk;
use super::{Held, Place, when};

/// How many marks at most a lane's answers and failures are drawn as across the run's time: a
/// lane's track on a page is about a thousand pixels wide, and a run makes thousands of requests.
const LANE_TICKS: u32 = 500;

/// How many phases of a sandbox's start a lane gives at most: its provider's first ones. A provider
/// may time any number, and each is a row of the start's card on the page.
// The card's other 11 rows and 16 phases, at 21 px a row, make a card of about 570 px, which a
// laptop's window holds.
const START_PHASES: usize = 16;

/// How many containers a lane's start names at most in each of its lists. A runner may hold
/// hundreds.
// Each list wraps in one row of the start's card, which a laptop's window holds with the rest.
// Five names of 63 characters wrap to 11 lines of it.
const START_CONTAINERS: usize = 5;

/// A log line as the page reads it: its fields, each string cut, with the byte it starts at and
/// its `when`. A line that is no JSON object comes as `unread` text.
pub fn record_json(byte: u64, line: &[u8]) -> Value {
    if let Ok(Value::Object(fields)) = serde_json::from_slice(line) {
        let mut record = cut(Value::Object(fields));
        record["when"] = json!(when(&record));
        record["byte"] = json!(byte);
        return record;
    }
    let text = cut(Value::String(String::from_utf8_lossy(line).into_owned()));
    json!({ "byte": byte, "unread": text })
}

/// `value` with each string cut as [`cut_text`] cuts it.
pub fn cut(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(cut_text(text)),
        Value::Array(values) => Value::Array(values.into_iter().map(cut).collect()),
        Value::Object(fields) => Value::Object(
            (fields.into_iter())
                .map(|(name, value)| (name, cut(value)))
                .collect(),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) => value,
    }
}

/// A text past [`progress::TEXT_SHOWN_BYTES`] cut there, at a character's start, and marked with
/// its whole length; a shorter one as it is.
pub fn cut_text(text: String) -> String {
    if text.len() <= progress::TEXT_SHOWN_BYTES {
        return text;
    }
    let shown = progress::clipped(&text, progress::TEXT_SHOWN_BYTES);
    format!("{shown} [{} bytes in all]", text.len())
}

/// The row of the run list for a run that has not ended.
pub fn live_row(held: &Held, at: &next::At) -> Row {
    let progress = held.readout.progress.clone();
    let listed = Listed::of(&held.record, held.task.clone(), None, progress, None);
    let id = held.record.id();
    Row::of(id, &listed, progress::now(), at)
}

/// The row of the run list for `row`, as `ls --json` gives it. It adds `started_over`, what the
/// view found of the run's log when it last read it again from its start.
pub fn listed_json(row: &Row, started_over: Option<&str>) -> Value {
    let mut json = match serde_json::to_value(row) {
        Ok(json) => json,
        // Serializing a map whose keys aren't strings fails, and a row holds none.
        Err(error) => unreachable!("a row serializes: {error}"),
    };
    if let Some(started_over) = started_over {
        json["started_over"] = json!(started_over);
    }
    json
}

/// A run's tokens, as a row of the run list gives them.
fn tokens_json(tokens: &Tokens, requests: u64) -> Value {
    json!(progress::Tokens::of(tokens, requests))
}

/// The values a run's result shows, each by its name, in their order, and how its work phase
/// ended, for a run that finished with a result; `null` for any other.
fn result_json(ending: Option<&Ending>) -> Value {
    let Some(Ending::Returned { values }) = ending else {
        return Value::Null;
    };
    let values: Vec<Value> = (values.iter())
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    json!({ "values": values })
}

struct Status {
    state: &'static str,
    verdict: String,
    stage: Option<Value>,
}

fn status(held: &Held, row: &Row, at: &next::At, place: &Place) -> Status {
    let id = &row.id;
    let publishing = held.ending.is_none() && held.readout.progress.is_none();
    let phase = row
        .phase
        .as_ref()
        .filter(|_| held.ending.is_none())
        .map(|phase| (phase, progress::time(phase), progress::bound(phase)));
    let verdict = match (&held.ending, &phase) {
        (Some(Ending::NoResult { why, logs }), _) => {
            let logs = match place {
                Place::Here => logs.clone(),
                Place::There { .. } => {
                    let wait = next::of_run("wait", at, id);
                    format!("to copy its record here: {wait}")
                }
            };
            format!("Run {id} {}; {logs}", cut_text(why.clone()))
        }
        (Some(ending), _) => cut_text(format!("Run {id} {}", progress::ending::how_ended(ending))),
        (None, Some((phase, time, bound))) if !publishing => {
            let (first, others) = phase.name.split_at(1);
            let first = first.to_uppercase();
            let task = row.task.as_deref().unwrap_or("-");
            let doing = &phase.doing;
            let separator = if doing.is_empty() { "" } else { ": " };
            format!("{first}{others} for {time} {bound}: {task}{separator}{doing}")
        }
        (None, _) => format!("Run {id} is publishing what its sandboxes run"),
    };
    Status {
        state: if publishing {
            "publishing"
        } else {
            row.state.name()
        },
        verdict,
        stage: phase.map(
            |(phase, time, bound)| json!({ "name": phase.name, "time": time, "bound": bound }),
        ),
    }
}

pub fn run_json(held: &Held, at: &next::At, place: &Place) -> Value {
    let record = &held.record;
    let id = record.id();
    let readout = &held.readout;
    let Readout { progress, unread } = readout;
    let now = progress::now();
    let listed = Listed::of(
        record,
        held.task.clone(),
        held.ending.clone(),
        progress.clone(),
        None,
    );
    let row = Row::of(id, &listed, now, at);
    let status = status(held, &row, at, place);
    let times = progress.as_ref().map(|progress| {
        let live_at = (held.ending.is_none()).then(|| now.since(progress.started));
        json!({
            "started_unix": progress.started.since_epoch().as_secs_f64(),
            "hard_end": progress.hard_end.as_secs_f64(),
            "last": progress.last.as_secs_f64(),
            "end": progress.end.map(|end| end.as_secs_f64()),
            "now": live_at.map(|at| at.as_secs_f64()),
        })
    });
    let summary = progress::summary_of(record, readout, &status.verdict);
    let failure = held.ending.as_ref().map(|ending| {
        let ended = progress
            .as_ref()
            .map(|p| p.end.unwrap_or(p.last).as_secs_f64());
        failure::ended_json(ending, ended, &held.failures)
    });
    let lanes = progress
        .as_ref()
        .map(|progress| with_failures(lanes(progress, held.talk.as_ref()), &held.failures));
    let unread =
        progress::unread(unread).map(|said| json!({ "count": unread.len(), "said": said }));
    let mut run = json!({
        "id": id,
        "task": held.task,
        "live": held.ending.is_none(),
        "state": status.state,
        "has_result": row.result.is_some(),
        "verdict": status.verdict,
        "stage": status.stage,
        "result": result_json(held.ending.as_ref()),
        "failure": failure,
        "failures": held.failures.json(),
        "other_build": record.other_build(),
        "times": times,
        "lanes": lanes,
        "talk": held.talk.as_ref().map(Talk::json),
        "model": progress.as_ref().map(|progress| model_json(&progress.model)),
        "cost": summary.cost,
        "driver": summary.driver.as_ref().map(driver_json),
        "summary": summary.text,
        "unread": unread,
        "end": held.fold.taken(),
        "log_epoch": held.log_epoch,
        "member": place.member(),
        "cancel": (place.cancels(Some(record)))
            .then(|| Offer::of(record, held.ending.is_none()))
            .flatten()
            .map(|offer| offer.json(id, at)),
    });
    // On a controller, the command names files on the machine of the member who sent the run.
    if matches!(place, Place::Here)
        && let Some(args) = ending::rerun_args(record, at)
    {
        run["again"] = json!({ "command": next::run_again(args) });
    }
    run
}

pub fn job_json(job: &Row, at: &next::At, place: &Place) -> Value {
    let id = &job.id;
    let why = job.note.as_deref().unwrap_or_default();
    let time = job.phase.as_ref().map(progress::time);
    let verdict = match &time {
        Some(time) => format!("Run {id} is building, for {time} so far"),
        None => format!("Run {id} never started: {why}"),
    };
    let never = || {
        failure::of_run(
            "never started",
            json!({ "kind": "run" }),
            Some(why.into()),
            None,
        )
    };
    let cancels = job.live() && place.cancels(None);
    json!({
        "id": id,
        "live": job.live(),
        "state": job.state.name(),
        "has_result": false,
        "verdict": verdict,
        "stage": time.map(|time| json!({ "name": job.state.name(), "time": time, "bound": "" })),
        "failure": (!job.live()).then(never),
        "failures": [],
        "end": 0,
        "log_epoch": 0,
        "member": place.member(),
        "cancel": cancels.then(|| Offer::Stop.json(id, at)),
    })
}

/// What the run's driver used, in the words of the summary's `driver:` line. `shown` is the
/// driver's CPU time, and `rows` each figure by its name, the job's after the driver's.
fn driver_json(used: &DriverUse) -> Value {
    let (driver, job) = progress::driver::figures(used);
    let job = (job.into_iter().flatten()).map(|(name, value)| (format!("job's {name}"), value));
    let rows: Vec<Value> = (driver.into_iter().chain(job))
        .map(|(name, value)| json!([name, value]))
        .collect();
    json!({ "shown": progress::driver::cpu(used), "rows": rows })
}

fn model_json(model: &ModelUse) -> Value {
    let ModelUse {
        requests,
        answers: _,
        failed,
        not_2xx,
        last_good: _,
        in_flight,
        took,
        first_tokens,
        tokens,
        by_model: _,
        unreported: _,
        dropped_headers,
        more_dropped_headers,
    } = model;
    let failed: Vec<Value> = (failed.iter())
        .map(|(code, count)| json!({ "code": code, "count": count }))
        .collect();
    let in_flight: Vec<Value> = (in_flight.iter())
        .map(|(request, since)| json!({ "request": request, "since": since.as_secs_f64() }))
        .collect();
    let median = |spans: &[Duration]| progress::median(spans).map(|span| span.as_secs_f64());
    json!({
        "requests": requests,
        "failed": failed,
        "not_2xx": not_2xx,
        "in_flight": in_flight,
        "took": { "median": median(took), "count": took.len() },
        "first_token": { "median": median(first_tokens), "count": first_tokens.len() },
        "tokens": tokens_json(tokens, *requests),
        "dropped_headers": dropped_headers,
        "more_dropped_headers": more_dropped_headers,
    })
}

/// A lane's sandbox. It has a `start` only if the log timed the sandbox's start.
fn sandbox(sandbox: &runtime::Sandbox) -> Value {
    let mut json = json!({
        "place": progress::placed(sandbox),
        "asked": sandbox.asked.as_secs_f64(),
        "started": sandbox.started.map(|at| at.as_secs_f64()),
        "gone": sandbox.gone.map(|at| at.as_secs_f64()),
        "deleted": sandbox.deleted,
    });
    if let Some(start) = &sandbox.start {
        json["start"] = start_json(start, sandbox.companions.as_deref());
    }
    json
}

/// The meetings of the containers of a sandbox that holds companions, each time in seconds since
/// the run started. `held` is `null` if the IR doesn't say how many it holds. `slowest` gives the
/// last to meet first, at most [`START_CONTAINERS`]. `unmet` gives the first in declared order of
/// those yet to meet, at most as many, and how many more there are as `more_unmet`.
fn containers_json(
    containers: &[(Container, Duration)],
    companions: Option<&[CompanionName]>,
) -> Option<Value> {
    let mut met: Vec<&(Container, Duration)> = containers.iter().collect();
    if met.is_empty() && companions.is_none_or(<[_]>::is_empty) {
        return None;
    }
    met.sort_by_key(|(_, at)| *at);
    let slowest: Vec<Value> = (met.iter().rev().take(START_CONTAINERS))
        .map(|(container, at)| json!({ "name": container, "met": at.as_secs_f64() }))
        .collect();
    let named: BTreeSet<String> = met
        .iter()
        .map(|(container, _)| container.to_string())
        .collect();
    let declared = companions.map(|companions| {
        iter::once(Container::Main).chain(companions.iter().cloned().map(Container::Companion))
    });
    let unmet: Vec<Container> = (declared.into_iter().flatten())
        .filter(|container| !named.contains(&container.to_string()))
        .collect();
    Some(json!({
        "held": companions.map(|companions| 1 + companions.len()),
        "met": met.len(),
        "first": met.first().map(|(_, at)| at.as_secs_f64()),
        "slowest": slowest,
        "unmet": unmet.iter().take(START_CONTAINERS).collect::<Vec<_>>(),
        "more_unmet": unmet.len().saturating_sub(START_CONTAINERS),
    }))
}

/// A sandbox's start, each time in seconds since the run started. It gives each phase from its
/// start to its end, at most [`START_PHASES`], and how many more there are as `more_phases`. It
/// gives `containers` only for a sandbox that holds `companions`, or whose log says it does.
fn start_json(start: &SandboxStart, companions: Option<&[CompanionName]>) -> Value {
    let SandboxStart {
        began,
        created,
        met,
        containers,
        phases,
    } = start;
    let more_phases = phases.len().saturating_sub(START_PHASES);
    let phases: Vec<Value> = (phases.iter().take(START_PHASES))
        .map(|StartPhase { name, began, took }| {
            json!({
                "name": cut_text(name.clone()),
                "from": began.as_secs_f64(),
                "to": began.saturating_add(*took).as_secs_f64(),
            })
        })
        .collect();
    let mut json = json!({
        "began": began.as_secs_f64(),
        "created": created.as_secs_f64(),
        "met": met.map(|at| at.as_secs_f64()),
        "phases": phases,
        "more_phases": more_phases,
    });
    if let Some(containers) = containers_json(containers, companions) {
        json["containers"] = containers;
    }
    json
}

fn shared_lanes(progress: &Progress) -> impl Iterator<Item = Value> {
    progress.shared.iter().map(|(index, service)| {
        json!({
            "lane": format!("shared {index}"), "kind": "target", "lifetime": "work_phase", "role": service.role,
            "sandbox": sandbox(&service.sandbox), "said": progress::work_target_line(service),
        })
    })
}

fn lanes(progress: &Progress, talk: Option<&Talk>) -> Vec<Value> {
    let now = progress.end.unwrap_or(progress.last);
    let span = now.as_secs_f64().max(1.0) / f64::from(LANE_TICKS);
    let answered = |caller: CallerName, json: &mut Value| {
        let answered = talk.and_then(|talk| talk.answered.get(&caller));
        let failed = talk.and_then(|talk| talk.failed.get(&caller));
        let (answered, failed) = (
            answered.map_or_default(Vec::as_slice),
            failed.map_or_default(Vec::as_slice),
        );
        json["answers"] = json!({ "count": answered.len(), "failed": failed.len() });
        let (answered, failed) = ticks(answered, failed, span);
        json["answered"] = json!(answered);
        json["failed"] = json!(failed);
    };
    let agents = progress.agents.iter().map(|(&caller, agent)| {
        let mut lane = json!({
            "lane": progress::caller_lane(caller),
            "caller": caller,
            "kind": "agent",
            "sandbox": sandbox(&agent.sandbox),
            "role": agent.role,
            "said": progress::agent_line(agent),
            "model": agent.model.as_ref().map(model_json),
        });
        answered(caller, &mut lane);
        lane
    });
    let shared = shared_lanes(progress);
    let calls = (progress.calls.iter()).map(|call| {
        let caller = CallerName::Job(call.job);
        let mut lane_json = json!({
            "lane": format!("job {}", call.job),
            "caller": caller,
            "kind": "target",
            "role": call.role,
            "of": call.of,
            "sandbox": sandbox(&call.sandbox),
            "said": progress::called(call, ""),
            "model": model_json(&call.model),
        });
        if let Some(shared) = call.shared {
            lane_json["service"] = json!(format!("shared {shared}"));
        }
        if let Some(holder) = call.caller {
            lane_json["holder"] = json!(progress::caller_lane(holder));
        }
        answered(caller, &mut lane_json);
        ((call.sandbox.asked, call.sandbox.asked), lane_json)
    });
    let leases = (progress.leases.iter()).map(|lease| {
        let lane = json!({
            "lane": format!("lease {}", lease.lease),
            "kind": "runner",
            "role": talk.and_then(|talk| talk.runners.get(&lease.lease)),
            "grant": lease.grant,
            "holder": progress::caller_lane(lease.holder),
            "sandbox": sandbox(&lease.sandbox),
            "said": progress::leased(lease, now),
            "work": talk.map(|talk| talk.work_json(lease.lease)),
        });
        (progress::sorted(progress, lease), lane)
    });
    let mut children: Vec<((Duration, Duration), Value)> = calls.chain(leases).collect();
    children.sort_by_key(|(begun, _)| *begun);
    agents
        .chain(shared)
        .chain(children.into_iter().map(|(_, lane)| lane))
        .collect()
}

/// `lanes`, each that failed with the failure that `failures` holds of it.
fn with_failures(mut lanes: Vec<Value>, failures: &Failures) -> Vec<Value> {
    let failed = failures.of_lanes();
    for lane in &mut lanes {
        if let Some(failure) = lane["lane"].as_str().and_then(|name| failed.get(name)) {
            lane["failure"] = failure.clone();
        }
    }
    lanes
}

/// The marks of a lane's `answered` and `failed` times: one per span of the run's time, at the
/// span's first failure if it has one, else its first answer.
fn ticks(answered: &[f64], failed: &[f64], span: f64) -> (Vec<f64>, Vec<f64>) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the span's index, clamped below the count of spans"
    )]
    let index = |time: f64| ((time / span).floor().max(0.0) as u32).min(LANE_TICKS - 1);
    let mut spans: BTreeMap<u32, (f64, Option<f64>)> = BTreeMap::new();
    for &time in answered {
        let first = spans.entry(index(time)).or_insert((time, None));
        first.0 = first.0.min(time);
    }
    for &time in failed {
        let first = spans.entry(index(time)).or_insert((time, None));
        first.1 = Some(first.1.map_or(time, |first| time.min(first)));
    }
    let ticks = spans
        .values()
        .map(|(answered, failed)| failed.unwrap_or(*answered));
    let failed = spans.values().filter_map(|(_, failed)| *failed);
    (ticks.collect(), failed.collect())
}
