//! Shared presentation of run records for the command line and the controller page.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, SystemTime};

use provider::UnixTime;
use runtime::{
    CallOf, CallSpan, CallerName, DriverUse, Ending, LeaseSpan, Place, Progress, ReadError,
    Readout, Record, Sandbox, Used, Writer,
};
use schema::ir::Name;
use schema::sandbox::op::{CommandEnd, TransferEnd};
use schema::words::counted;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use stdx::terminal::Text;

mod agent;
mod child;
mod clip;
mod cost;
pub mod driver;
pub mod ending;
pub mod listing;
mod model;
mod row;

pub use agent::{caller_lane, line as agent_line};
use child::{call_end, call_name, command, exited, lease_end, lease_name, over_budget};
pub use child::{called, leased};
use clip::Clip;
pub use clip::clipped;
use cost::usd;
pub use model::median;
use model::model;
pub use row::lines::{ENDED_SHOWN, bound, time};
use row::lines::{Layout, Scope, json, lines};
pub use row::{Returned, Row, Step, Tokens};

/// How long after a run ended `ls` lists it without a prefix that names it: what is live, and
/// how the runs of the last day ended, are what a person asks it for.
pub const LISTED_FOR: Duration = Duration::from_hours(24);

/// The machine's clock now, or the epoch if it reads before that: the time of the rows that `ls`
/// and the view list. The runtime and the providers take time from their own clocks.
pub fn now() -> UnixTime {
    UnixTime::of(SystemTime::now()).unwrap_or(UnixTime::EPOCH)
}

/// The time before which an ended run isn't listed: none, if `prefixes` name runs or `every` asks
/// for each run.
pub fn listed_since(prefixes: &[String], every: bool, now: UnixTime) -> Option<UnixTime> {
    let since = || UnixTime::after_epoch(now.since_epoch().saturating_sub(LISTED_FOR));
    (prefixes.is_empty() && !every).then(since)
}

/// The runs that `ls` lists, by id.
#[derive(Default, Serialize, Deserialize)]
pub struct Listing {
    pub runs: BTreeMap<String, Entry>,
}

/// A run that `ls` can't list, and why, as `ls` says it. `unread` is what of the run's log this
/// `pumpkin` can't read, as a row's is, if it read the log before it failed.
#[derive(Serialize, Deserialize)]
pub struct Unlisted {
    pub id: String,
    pub unread: Option<String>,
    pub message: String,
}

/// A run in a listing.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    Row(Box<Row>),
    /// A run that ended before `listed_since`, which `ls` counts, but doesn't read.
    Older,
}

impl Entry {
    pub fn row(&self) -> Option<&Row> {
        match self {
            Self::Row(row) => Some(row),
            Self::Older => None,
        }
    }
}

/// A run as `ls` shows it: a job of a controller that has yet to start the run, or a run that
/// has a record.
pub enum Listed {
    /// A job on the controller whose unit is still running before its run has a record.
    Building,
    /// A job on the controller that has ended, whose run has no record in the controller's runs
    /// directory.
    Unstarted,
    /// A run whose record this `pumpkin` can't read, made by another build.
    Unread(Unread),
    /// A run whose record is begun.
    Run(Box<Run>),
}

/// The build that made a record that this `pumpkin` can't read.
pub enum Unread {
    /// A build shown as a [`runtime::Build`] is.
    Build(String),
    /// A build from before records named theirs.
    Older,
}

pub struct Run {
    task: Option<String>,
    ending: Option<Ending>,
    progress: Option<Progress>,
    used: Option<Used>,
    asked: Option<Duration>,
}

impl Listed {
    /// The run in `dir`, whose record failed to read with `error`, if the record is in a form
    /// that this build doesn't read and another build made it; else `error`.
    pub fn unread(dir: &Path, error: ReadError) -> Result<Self, String> {
        match error {
            // A record that couldn't be read says nothing of its form, whoever made it.
            ReadError::Failed(error) => Err(error),
            ReadError::Form(error) => match runtime::writer(dir) {
                Ok(Writer::Other(build)) => Ok(Self::Unread(Unread::Build(build))),
                Ok(Writer::Older) => Ok(Self::Unread(Unread::Older)),
                Ok(Writer::This) | Err(_) => Err(error),
            },
        }
    }

    /// The run of `record`, with what its record says: its workflow's name, how it ended, what
    /// its log says, and what its driver recorded that it used, at its end.
    pub fn of(
        record: &Record,
        task: Option<String>,
        ending: Option<Ending>,
        progress: Option<Progress>,
        used: Option<Used>,
    ) -> Self {
        Self::Run(Box::new(Run {
            task,
            ending,
            progress,
            used,
            asked: runtime::minted(record.id()),
        }))
    }
}

/// What a run is doing or how it ended, by name, and in the order that the totals list them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Building,
    Running,
    Finished,
    Failed,
    Interrupted,
    Lost,
    Unstarted,
    Unread,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Building => "building",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Lost => "lost",
            Self::Unstarted => "unstarted",
            Self::Unread => "unread",
        }
    }

    /// Whether a run in this state is live, or its job is yet to start it.
    fn live(self) -> bool {
        match self {
            Self::Building | Self::Running => true,
            Self::Finished
            | Self::Failed
            | Self::Interrupted
            | Self::Lost
            | Self::Unstarted
            | Self::Unread => false,
        }
    }
}

pub fn unread(unread: &[runtime::Unread]) -> Option<String> {
    let first = unread.first()?;
    Some(format!(
        "{} of its log can't be read by this pumpkin, the first at {}",
        counted(unread.len(), "part"),
        Text::line(&first.to_string())
    ))
}

/// A step of a live run. `since` and `bound` are times since the run started.
struct Phase {
    name: String,
    since: Duration,
    bound: Option<Duration>,
    doing: String,
}

fn phase(progress: &Progress, at: Duration) -> Phase {
    let flying = in_flight(&progress.model, at);
    let Progress {
        hard_end,
        agents,
        shared,
        calls,
        leases,
        work_end,
        ..
    } = progress;
    // Once the work phase has ended, the core ends the run by its hard end.
    if let Some(work_end) = *work_end {
        if let Some(call) = calls.iter().find(|call| call.of == CallOf::Final) {
            let (since, bound) = match &call.end {
                // The delete of its sandbox goes on for as long as the provider can't be reached.
                Some((at, ..)) => (*at, None),
                None => (
                    call.sandbox.asked,
                    call_bound(call).map(|bound| bound.min(*hard_end)),
                ),
            };
            return Phase {
                name: "final call".to_owned(),
                since,
                bound,
                doing: on(call) + &flying,
            };
        }
        let agents = agents
            .values()
            .filter(|agent| agent.sandbox.gone.is_none())
            .map(|agent| format!("{}'s sandbox", agent.role));
        let shared = shared
            .values()
            .filter(|service| service.sandbox.gone.is_none());
        let shared = shared.map(|service| format!("{}'s sandbox", service.role));
        let calls = calls.iter().filter(|call| call.sandbox.gone.is_none());
        let calls = calls.map(|call| format!("job {}", call.job));
        let leases = leases.iter().filter(|lease| lease.sandbox.gone.is_none());
        let leases = leases.map(|lease| format!("lease {}", lease.lease));
        let waited: Vec<String> = agents.chain(shared).chain(calls).chain(leases).collect();
        let doing = match waited.split_last() {
            None => "the final call's start".to_owned(),
            Some((last, [])) => format!("the end of {last}"),
            Some((last, rest)) => format!("the end of {} and {last}", rest.join(", ")),
        };
        return Phase {
            name: "ending".to_owned(),
            since: work_end,
            bound: (waited.is_empty() || at < *hard_end).then_some(*hard_end),
            doing: doing + &flying,
        };
    }
    agent::work(progress, at)
}

fn in_flight(model: &runtime::ModelUse, at: Duration) -> String {
    let Some((request, since)) = (model.in_flight.iter()).min_by_key(|(_, since)| **since) else {
        return String::new();
    };
    let longest = span(at.saturating_sub(*since));
    match model.in_flight.len() {
        1 => format!("; model request {request} in flight for {longest}"),
        count => {
            format!("; {count} model requests in flight, the longest, {request}, for {longest}")
        }
    }
}

fn children(progress: &Progress, at: Duration) -> Vec<Phase> {
    let calls = progress.calls.iter().filter_map(|call| match &call.of {
        CallOf::Function(function) => Some((call, function)),
        CallOf::Final => None,
    });
    let calls = calls
        .filter(|(call, _)| call.sandbox.gone.is_none())
        .map(|(call, function)| {
            let asked = call.sandbox.asked;
            ((asked, asked), call_phase(call, function))
        });
    let leases = progress.leases.iter();
    let leases = leases
        .filter(|lease| lease.sandbox.gone.is_none())
        .map(|lease| {
            let Sandbox {
                startup,
                asked,
                started,
                ..
            } = &lease.sandbox;
            let mut on = lease.grant.clone();
            let _ = write!(on, " of {}", caller_lane(lease.holder));
            let _ = write!(on, " on {}", placed(&lease.sandbox));
            let (since, bound, mut doing) = match (lease.closed, started) {
                (Some((closed, _)), _) => {
                    let doing = format!("{on}, {}; its sandbox isn't gone yet", lease_end(lease));
                    (closed, None, doing)
                }
                (None, Some(ready)) => {
                    let bound = lease.ready_for.map(|ready_for| *ready + ready_for);
                    let busy = span(lease.busy(at));
                    (*ready, bound, format!("{on}, ready, {busy} busy"))
                }
                (None, None) => {
                    let bound = startup.map(|startup| *asked + startup);
                    (*asked, bound, format!("{on}, starting"))
                }
            };
            if let Some(last) = &lease.last {
                let _ = write!(doing, "; {}", command(last));
            }
            let phase = Phase {
                name: format!("lease {}", lease.lease),
                since,
                bound,
                doing,
            };
            (sorted(progress, lease), phase)
        });
    let shared = progress.shared.values();
    let shared = shared
        .filter(|service| service.sandbox.gone.is_none())
        .map(|service| {
            let asked = service.sandbox.asked;
            ((asked, asked), work_target_phase(service))
        });
    let members = agent::children(progress, at);
    let mut children: Vec<((Duration, Duration), Phase)> =
        members.chain(shared).chain(calls).chain(leases).collect();
    // By when they began, stably, so that a call and a lease begun at once keep the core's order.
    children.sort_by_key(|(begun, _)| *begun);
    children.into_iter().map(|(_, child)| child).collect()
}

fn work_target_phase(service: &runtime::SharedSpan) -> Phase {
    let Sandbox {
        startup,
        asked,
        started,
        ..
    } = &service.sandbox;
    let (since, bound) = match started {
        Some(started) => (*started, None),
        None => (*asked, startup.map(|startup| *asked + startup)),
    };
    Phase {
        name: service.role.clone(),
        since,
        bound,
        doing: work_target_line(service),
    }
}

fn call_phase(call: &CallSpan, function: &str) -> Phase {
    let mut doing = format!("{function} call on {}", placed(&call.sandbox));
    if let Some(caller) = call.caller {
        let _ = write!(doing, " for {}", caller_lane(caller));
    }
    let (since, bound) = if let Some((at, ..)) = &call.end {
        let _ = write!(doing, ", {}", releasing(call));
        (*at, None)
    } else {
        if call.sandbox.started.is_none() {
            doing.push_str(", starting");
        }
        (call.sandbox.asked, call_bound(call))
    };
    Phase {
        name: format!("job {}", call.job),
        since,
        bound,
        doing,
    }
}

/// By when, since the run started, call `call` ends at the latest: its timeout after its sandbox
/// started, or, before that, after its class's startup, if the record says.
fn call_bound(call: &CallSpan) -> Option<Duration> {
    let Sandbox {
        asked,
        startup,
        started,
        ..
    } = &call.sandbox;
    let started = started.or_else(|| startup.map(|startup| *asked + startup));
    started.map(|started| started + call.timeout)
}

/// When the sandbox of `lease`, of the run whose log says `progress`, comes among the run's: under
/// the call that holds it, if one does, by when the core began each.
pub fn sorted(progress: &Progress, lease: &LeaseSpan) -> (Duration, Duration) {
    let asked = lease.sandbox.asked;
    let call = (progress.calls.iter()).find(|call| CallerName::Job(call.job) == lease.holder);
    (call.map_or(asked, |call| call.sandbox.asked), asked)
}

fn on(call: &CallSpan) -> String {
    let state = match (&call.end, call.sandbox.started) {
        (Some(_), _) => format!(", {}", releasing(call)),
        (None, Some(_)) => String::new(),
        (None, None) => ", starting".to_owned(),
    };
    format!("job {} on {}{state}", call.job, placed(&call.sandbox))
}

// What a call whose end has come, and whose sandbox is still being deleted, is doing.
fn releasing(call: &CallSpan) -> String {
    format!("ended: {}; its sandbox isn't gone yet", call_end(call))
}

fn place(place: Option<&Place>) -> String {
    place.map_or("-".to_owned(), |place| {
        format!("{}/{}", place.provider, place.class)
    })
}

pub fn placed(sandbox: &Sandbox) -> String {
    format!("{}{}", place(sandbox.place.as_ref()), gpus(sandbox))
}

fn gpus(sandbox: &Sandbox) -> String {
    let needed = (sandbox.needs.as_ref()).map(|gpu| {
        let count = usize::try_from(gpu.count.get()).unwrap_or(usize::MAX);
        vec![gpu.model.as_str(); count]
    });
    let seen: Option<Vec<&str>> =
        (sandbox.gpus.as_ref()).map(|gpus| gpus.iter().map(String::as_str).collect());
    match (sandbox.started, needed, seen) {
        (None, _, _) | (Some(_), None, None) => String::new(),
        (Some(_), Some(_), None) => " with unknown GPUs".to_owned(),
        (Some(_), needed, Some(seen)) => {
            let mut shown = format!(" with {}", models(&seen));
            if needed.as_ref() != Some(&seen) {
                let needed = needed.map_or("no GPU".to_owned(), |needed| models(&needed));
                let _ = write!(shown, " (its role needs {needed})");
            }
            shown
        }
    }
}

fn models(models: &[&str]) -> String {
    let mut counted: Vec<(&str, usize)> = Vec::new();
    for &model in models {
        match counted.iter_mut().find(|(counted, _)| *counted == model) {
            Some((_, count)) => *count += 1,
            None => counted.push((model, 1)),
        }
    }
    let counted = counted.into_iter().map(|(model, count)| match count {
        1 => model.to_owned(),
        count => format!("{count} × {model}"),
    });
    counted.collect::<Vec<_>>().join(", ")
}

/// The most bytes of a result's values that the words for a run show; the record keeps them
/// whole.
// A body may return 1 MiB. The bound is `kubectl describe`'s, past which it shortens an annotation:
// https://github.com/kubernetes/kubernetes/blob/af46c47ce925f4c4ad5cc8d1fca46c7b77d13b38/staging/src/k8s.io/kubectl/pkg/describe/describe.go#L4966
const RESULT_SHOWN_BYTES: usize = 140;

/// The most bytes of a text, such as the reason a call failed or a string of a log's record, that
/// is shown whole; the record keeps it whole.
// Pumpkin's own reasons say what is wrong, then what to do. They run to a few hundred bytes, and a
// bound of 140 would cut off what to do. A body may also fail with a command's 1 MiB of output.
// 8 KiB holds each reason that Pumpkin writes, and a page that shows many cut ones stays light.
pub const TEXT_SHOWN_BYTES: usize = 8 * 1024;

/// `values` as `name=value`, separated by spaces, cut after `RESULT_SHOWN_BYTES`: a number with
/// two decimals, four if it is below one, and no trailing zero; any other value as compact JSON.
pub fn shown_values(values: &[(Name, Value)]) -> String {
    let mut shown = Clip::new(RESULT_SHOWN_BYTES);
    for (index, (name, value)) in values.iter().enumerate() {
        let space = if index == 0 { "" } else { " " };
        // A write fails once the words pass the bound, so a long value is never copied whole.
        let written = match value.as_f64() {
            Some(number) => write!(shown, "{space}{name}={}", number_shown(number)),
            None => write!(shown, "{space}{name}={value}"),
        };
        if written.is_err() {
            break;
        }
    }
    shown.text()
}

/// `number` with two decimals, four if it is below one, and no trailing zero.
fn number_shown(number: f64) -> String {
    let decimals = if number.abs() >= 1.0 { 2 } else { 4 };
    let number = format!("{number:.decimals$}");
    let number = number.trim_end_matches('0').trim_end_matches('.');
    if number == "-0" { "0" } else { number }.to_owned()
}

/// How a call that failed for `reason` ended, in words: `failed: ` and the reason, escaped onto
/// one line and cut after [`TEXT_SHOWN_BYTES`].
pub fn call_failed(reason: &str) -> String {
    format!("failed: {}", clipped(Text::line(reason), TEXT_SHOWN_BYTES))
}

pub fn command_ended(end: &CommandEnd) -> String {
    match end {
        CommandEnd::TimedOut => "timed out".to_owned(),
        CommandEnd::Unstarted => "didn't start".to_owned(),
        CommandEnd::Exited(status) => exited(*status),
    }
}

pub fn transfer_ended(end: &TransferEnd) -> String {
    match end {
        TransferEnd::Moved { entries, bytes } => format!(
            "moved {}, {}",
            counted(*entries, "entry"),
            counted(*bytes, "byte")
        ),
        TransferEnd::Failed(reason) => format!("failed: {}", Text::line(reason)),
    }
}

/// What a call's result shows, or `a result` if it shows nothing.
fn result(values: &[(Name, Value)]) -> String {
    if values.is_empty() {
        "a result".to_owned()
    } else {
        shown_values(values)
    }
}

/// `column_span` without a trailing `00s` or `00m`, such as `3m` or `2h`.
pub fn span(span: Duration) -> String {
    let column = column_span(span);
    let sentence = (column.strip_suffix("00s")).or_else(|| column.strip_suffix("00m"));
    sentence.map_or_else(|| column.clone(), str::to_owned)
}

/// `42s`, `3m07s` or `2h05m`: of a span below a minute, below an hour, and longer.
fn column_span(span: Duration) -> String {
    let seconds = span.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    match (hours, minutes, seconds) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, seconds) => format!("{minutes}m{seconds:02}s"),
        (hours, minutes, _) => format!("{hours}h{minutes:02}m"),
    }
}

pub struct Summary {
    pub text: Option<String>,
    pub cost: Option<CostSummary>,
    pub driver: Option<runtime::DriverUse>,
}

pub fn summary_of(record: &Record, readout: &Readout, ended: &str) -> Summary {
    let Readout { progress, unread } = readout;
    let unread = self::unread(unread);
    let driver = record.driver_use();
    let Some(progress) = progress else {
        return Summary {
            text: unread.map(|unread| format!("run {}: {unread}\n", record.id())),
            cost: None,
            driver: driver.ok().flatten(),
        };
    };
    let ran = span(progress.end.unwrap_or(progress.last));
    let mut summary = match runtime::minted(record.id()) {
        Some(asked) => format!(
            "run {} started {} after it was asked for, and ran {ran}:\n",
            record.id(),
            span(progress.started.since_epoch().saturating_sub(asked))
        ),
        None => format!("run {} ran {ran}:\n", record.id()),
    };
    let incomplete = match record.used() {
        Ok(Some(used)) if used.incomplete_log => {
            summary.push_str("  the log is incomplete, so usage and cost may be higher\n");
            true
        }
        Err(error) => {
            let error = Text::line(&error.to_string());
            let _ = writeln!(summary, "  recorded usage can't be read: {error}");
            true
        }
        Ok(_) => false,
    };
    let cost = cost::summary(progress, incomplete);
    let prices = cost.is_some().then_some(&progress.token_prices);
    summarize_roles(&mut summary, record, progress, prices, ended);
    match record.ir() {
        Ok(ir) => {
            for line in ir
                .iter()
                .flat_map(|ir| cost::budgets(progress, ir, incomplete))
            {
                let _ = writeln!(summary, "  {line}");
            }
        }
        Err(error) => {
            let error = Text::line(&error.to_string());
            let _ = writeln!(summary, "  its budgets can't be read: {error}");
        }
    }
    let _ = writeln!(summary, "  sandboxes: {}", sandboxes(progress));
    summarize(&mut summary, &driver);
    if let Some(cost) = &cost {
        let _ = writeln!(summary, "  cost: {}", cost.said);
    }
    if let Some(unread) = unread {
        let _ = writeln!(summary, "  {unread}");
    }
    Summary {
        text: Some(summary),
        cost,
        driver: driver.ok().flatten(),
    }
}

fn summarize_roles(
    summary: &mut String,
    record: &Record,
    progress: &Progress,
    prices: Option<&BTreeMap<String, runtime::TokenPrices>>,
    ended: &str,
) {
    let now = progress.end.unwrap_or(progress.last);
    agent::summarize(summary, record, progress, prices);
    shared_summary(summary, progress);
    let calls = (progress.calls.iter()).map(|call| {
        let asked = call.sandbox.asked;
        let mut line = called(call, ended);
        if call.model.requests > 0 {
            let model = model(&call.model, prices);
            let _ = write!(line, "\n{:>9}   model: {model}", "");
        }
        ((asked, asked), line)
    });
    let leases = (progress.leases.iter()).map(|lease| {
        let step = if matches!(lease.holder, CallerName::Job(_)) {
            "  "
        } else {
            ""
        };
        (
            sorted(progress, lease),
            format!("{step}{}", leased(lease, now)),
        )
    });
    let mut children: Vec<((Duration, Duration), String)> = calls.chain(leases).collect();
    // By time, stably, so that a call and a lease begun at once keep the core's order.
    children.sort_by_key(|(begun, _)| *begun);
    for ((_, asked), line) in children {
        let _ = writeln!(summary, "  {:>7} {line}", clock(asked));
    }
    // A run whose roles have no route made no model request.
    if progress.agents.values().any(|agent| agent.model.is_some()) || progress.model.requests > 0 {
        let model = model(&progress.model, prices);
        let _ = writeln!(summary, "  model: {model}");
    }
}

fn shared_summary(summary: &mut String, progress: &Progress) {
    for service in progress.shared.values() {
        let _ = writeln!(
            summary,
            "  {:>7} {}",
            clock(service.sandbox.asked),
            work_target_line(service)
        );
    }
}

pub fn work_target_line(service: &runtime::SharedSpan) -> String {
    let state = if let Some(reason) = &service.failure {
        format!("failed: {}", Text::line(reason))
    } else if service.sandbox.gone.is_some() {
        "ended".to_owned()
    } else if service.sandbox.started.is_some() {
        "running".to_owned()
    } else {
        "starting".to_owned()
    };
    format!(
        "`work_phase` target {} on {}: {state}",
        service.role,
        placed(&service.sandbox)
    )
}

fn sandboxes(progress: &Progress) -> String {
    let placed: Vec<String> = (progress.sandboxes().into_iter())
        .map(|(place, used)| {
            let mut placed = format!(
                "{} on {}/{}, {} in all",
                used.count,
                place.provider,
                place.class,
                span(used.lasted)
            );
            if let Some((charged, busy)) = used.charged {
                let _ = write!(placed, ", leases charged {}", span(charged));
                let _ = write!(placed, ", {} of it busy", span(busy));
            }
            if let (Some(price), Some(usd)) = (used.usd_per_hour, used.usd()) {
                let _ = write!(placed, ", ${usd:.2} at ${price} an hour");
            }
            let _ = match (used.created, used.deleted) {
                (0, _) => write!(placed, ", none created"),
                (created, deleted) if deleted == created => {
                    write!(placed, ", {created} created, all deleted")
                }
                (created, deleted) => write!(placed, ", {created} created, {deleted} deleted"),
            };
            if used.missed > 0 {
                let _ = write!(
                    placed,
                    ", and nothing was found to delete of {} that had run: see whether any still does",
                    used.missed
                );
            }
            placed
        })
        .collect();
    if placed.is_empty() {
        return "none".to_owned();
    }
    placed.join("; ")
}

/// A time since the run started, as `3:07` or `2:05:00`.
fn clock(at: Duration) -> String {
    let seconds = at.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if hours == 0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}

/// The lines that say what the run has done so far, in the order of the time that each says.
fn milestones(progress: &Progress) -> Vec<String> {
    let mut milestones = Vec::new();
    for agent in progress.agents.values() {
        if let Some(at) = agent.sandbox.started {
            let on = place(agent.sandbox.place.as_ref());
            milestones.push((at, format!("{} started on {on}", agent.role)));
        }
        milestones.extend(agent::failed(agent));
    }
    for service in progress.shared.values() {
        let which = format!("`work_phase` target {}", service.role);
        if let Some(at) = service.sandbox.started {
            let on = place(service.sandbox.place.as_ref());
            milestones.push((at, format!("{which} started on {on}")));
        }
        if let Some(gone) = service.sandbox.gone {
            let failed = (service.failure.as_ref())
                .map_or_default(|reason| format!(": failed: {}", Text::line(reason)));
            milestones.push((gone, format!("{which} ended{failed}")));
        }
    }
    // Ahead of the ends of the leases it closes and the final call's ask at the same instant.
    if let Some(work_end) = progress.work_end {
        milestones.push((work_end, "the work phase ended".to_owned()));
    }
    for lease in &progress.leases {
        let which = lease_name(lease);
        let on = place(lease.sandbox.place.as_ref());
        milestones.push((lease.sandbox.asked, format!("{which} asked on {on}")));
        if let Some(ready) = lease.sandbox.started {
            milestones.push((ready, format!("{which} ready{}", gpus(&lease.sandbox))));
        }
        if let Some(gone) = lease.sandbox.gone {
            milestones.push((gone, format!("{which} ended: {}", lease_end(lease))));
        }
    }
    for call in &progress.calls {
        let on = place(call.sandbox.place.as_ref());
        milestones.push((
            call.sandbox.asked,
            format!("{} asked on {on}", call_name(call)),
        ));
        if let Some(started) = call.sandbox.started {
            let started_line = format!("{} started{}", call_name(call), gpus(&call.sandbox));
            milestones.push((started, started_line));
        }
        if let Some(at) = child::ended(call) {
            let (ended, over_budget) = (call_end(call), over_budget(call));
            milestones.push((
                at,
                format!("{} ended: {ended}{over_budget}", call_name(call)),
            ));
        }
    }
    for (at, sandbox, said) in &progress.waits {
        let said = Text::line(said);
        milestones.push((*at, format!("waiting for sandbox {sandbox}: {said}")));
    }
    // By time, stably, so that a call asked and ended at once keeps its order.
    milestones.sort_by_key(|(at, _)| *at);
    milestones
        .into_iter()
        .map(|(at, milestone)| format!("{:>7} {milestone}", clock(at)))
        .collect()
}

fn summarize(summary: &mut String, used: &Result<Option<DriverUse>, ReadError>) {
    let _ = match used {
        Ok(None) => Ok(()),
        Ok(Some(used)) => {
            let (driver, job) = driver::figures(used);
            let job = job.map(|job| format!("; job: {}", said(&job)));
            writeln!(
                summary,
                "  driver: {}{}",
                said(&driver),
                job.unwrap_or_default()
            )
        }
        Err(error) => {
            let error = Text::line(&error.to_string());
            writeln!(summary, "  what its driver used can't be read: {error}")
        }
    };
}

fn said(figures: &[(String, String)]) -> String {
    let said: Vec<String> = (figures.iter())
        .map(|(name, value)| format!("{name} {value}"))
        .collect();
    said.join(", ")
}

#[derive(Serialize)]
pub struct CostSummary {
    shown: String,
    said: String,
}
