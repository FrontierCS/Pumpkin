//! The agent's phase during work and its command's ending in a record.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use runtime::{AgentEnd, AgentSpan, CallerName, Record};
use schema::sandbox::ExitStatus;
use schema::words::counted;
use stdx::terminal::Text;

use super::child::exited;
use super::model::{answered, failed_upstream, model};
use super::{Phase, RESULT_SHOWN_BYTES, clipped, clock, in_flight, placed, span};

fn phase(
    name: &str,
    agent: &AgentSpan,
    model: &runtime::ModelUse,
    deadline: Option<Duration>,
    work_started: Option<Duration>,
    at: Duration,
) -> Phase {
    let flying = in_flight(model, at);
    let who = if name == "agent" { "the agent" } else { name };
    let on = placed(&agent.sandbox);
    let Some(started) = agent.sandbox.started else {
        return Phase {
            name: "starting".to_owned(),
            since: Duration::ZERO,
            bound: agent.sandbox.startup,
            doing: format!("{who} on {on}") + &flying,
        };
    };
    let requests = counted(model.requests, "model request");
    // What wasn't good: each stated failure, and each status once one isn't a whole 2xx.
    let statuses = answered(model).filter(|_| model.not_2xx > 0);
    let not_good: Vec<String> = failed_upstream(model).into_iter().chain(statuses).collect();
    let not_good = not_good.join("; ");
    let doing = match (agent.model.is_some(), model.last_good) {
        (false, _) => format!("{who} on {on}"),
        (true, Some(last)) if not_good.is_empty() => format!(
            "{requests}, the last answered {} ago",
            span(at.saturating_sub(last))
        ),
        (true, Some(last)) => format!(
            "{requests}, {not_good}; the last good one answered {} ago",
            span(at.saturating_sub(last))
        ),
        (true, None) if model.requests == 0 => "no model request answered yet".to_owned(),
        (true, None) => format!("{requests}, {not_good}; no good one answered yet"),
    };
    Phase {
        name: name.to_owned(),
        since: started,
        bound: work_started
            .zip(deadline)
            .map(|(start, deadline)| start.saturating_add(deadline)),
        doing: doing + &flying,
    }
}

pub fn caller_lane(caller: CallerName) -> String {
    caller.to_string().replace('-', " ")
}

pub fn line(agent: &AgentSpan) -> String {
    let mut line = format!("{} on {}", agent.role, placed(&agent.sandbox));
    if let Some(started) = agent.sandbox.started {
        let _ = write!(line, ", started at {}", clock(started));
    }
    match &agent.end {
        Some((at, AgentEnd::Exited(status))) => {
            let _ = write!(line, ", {} at {}", exited(*status), clock(*at));
        }
        Some((at, AgentEnd::Failed(reason))) => {
            let reason = Text::line(reason);
            let _ = write!(line, ", failed at {}: {reason}", clock(*at));
        }
        None => {}
    }
    if let Some(work_end) = agent.work_end {
        let _ = write!(line, "; its work ended at {}", clock(work_end));
    }
    if let Some(why) = &agent.uncollected {
        let why = Text::line(why);
        let _ = write!(line, "; not all that it left was collected: {why}");
    }
    line
}

pub fn failed(agent: &AgentSpan) -> Option<(Duration, String)> {
    let (at, end) = agent.end.as_ref()?;
    let how = match end {
        AgentEnd::Exited(ExitStatus::Code(0)) => return None,
        AgentEnd::Exited(status) => exited(*status),
        AgentEnd::Failed(reason) => format!("failed: {}", Text::line(reason)),
    };
    Some((*at, format!("{} {how}", agent.role)))
}

pub fn work(progress: &runtime::Progress, at: Duration) -> Phase {
    let agents = &progress.agents;
    let flying = in_flight(&progress.model, at);
    let working = agents
        .values()
        .filter(|agent| agent.work_end.is_none())
        .count();
    match progress.work_started {
        Some(started) => Phase {
            name: "work".to_owned(),
            since: started,
            bound: progress
                .deadline
                .map(|deadline| started.saturating_add(deadline)),
            doing: format!("{} working{flying}", counted(working, "agent")),
        },
        None => Phase {
            name: "starting".to_owned(),
            since: Duration::ZERO,
            bound: agents
                .values()
                .filter_map(|agent| agent.sandbox.startup)
                .max(),
            doing: counted(agents.len(), "agent") + &flying,
        },
    }
}

pub fn children(
    progress: &runtime::Progress,
    at: Duration,
) -> impl Iterator<Item = ((Duration, Duration), Phase)> {
    let no_route = runtime::ModelUse::default();
    progress
        .agents
        .values()
        .filter(|agent| agent.work_end.is_none())
        .map(move |agent| {
            let child = phase(
                &agent.role,
                agent,
                agent.model.as_ref().unwrap_or(&no_route),
                progress.deadline,
                progress.work_started,
                at,
            );
            ((agent.sandbox.asked, agent.sandbox.asked), child)
        })
}

pub fn summarize(
    summary: &mut String,
    record: &Record,
    progress: &runtime::Progress,
    prices: Option<&BTreeMap<String, runtime::TokenPrices>>,
) {
    for agent in progress.agents.values() {
        let line = line(agent);
        let _ = writeln!(summary, "  {:>7} {line}", clock(agent.sandbox.asked));
        if failed(agent).is_some()
            && let Some((stderr, last)) = record.agent_stderr(&agent.role)
        {
            let last = clipped(Text::line(&last), RESULT_SHOWN_BYTES);
            let _ = writeln!(summary, "{:>9}   {stderr}: {last}", "");
        }
        if let Some(usage) = &agent.model {
            let _ = writeln!(summary, "{:>9}   model: {}", "", model(usage, prices));
        }
    }
}
