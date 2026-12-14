//! What `outcome.json` says of how a run ended, in the one form that the run writes and a reader
//! reads back.

use decision::{CallResult, Outcome, PayloadRef};
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::ExitStatus;
use schema::workflow::Workflow;
use serde::{Deserialize, Serialize};

use super::Shown;
use crate::{Signal, Stopped};

/// How a run ended: it finished, or it stopped without an outcome, as [`Stopped`] says.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Ended {
    Finished(Finished),
    Failed { reason: String },
    Interrupted { signal: Signal },
}

/// The recorded ending and optional submission of every agent, plus the final body's result.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Finished {
    agents: Vec<AgentEnding>,
    pub(crate) verdict: Verdict,
}

#[derive(Debug, Serialize, Deserialize)]
struct AgentEnding {
    role: Name,
    work_end: WorkEnd,
    submission: Option<Submission>,
    #[serde(skip_serializing_if = "Option::is_none")]
    route_failure: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum WorkEnd {
    Deadline,
    Finalized,
    AgentExited { status: ExitStatus },
    AgentFailed { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Verdict {
    Returned { result: Returned },
    NoResult { failure: Failure },
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Submission {
    payload: Payload,
    finalized: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Payload {
    size: u64,
    digest: Sha256Digest,
}

/// What the final call returned: each name with its value, in the body's order.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Returned {
    values: Vec<Shown>,
}

#[cfg(all(target_os = "linux", feature = "live"))]
impl Returned {
    pub(crate) fn values(self) -> Vec<(Name, serde_json::Value)> {
        let values = self.values.into_iter();
        values.map(|shown| (shown.name, shown.value)).collect()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Failure {
    Timeout,
    Error { reason: String },
}

impl Ended {
    pub(super) fn of(workflow: &Workflow, ended: Result<&Outcome, &Stopped>) -> Self {
        match ended {
            Ok(outcome) => Self::Finished(Finished::of(workflow, outcome)),
            Err(Stopped::Failed(reason)) => Self::Failed {
                reason: reason.clone(),
            },
            Err(Stopped::Interrupted(signal)) => Self::Interrupted { signal: *signal },
        }
    }
}

impl Finished {
    fn of(workflow: &Workflow, outcome: &Outcome) -> Self {
        let agents = outcome
            .agents
            .iter()
            .map(|agent| AgentEnding {
                role: workflow.sandbox(agent.agent.role()).name.clone(),
                work_end: (&agent.work_end).into(),
                submission: agent.submission.as_ref().map(Into::into),
                route_failure: agent.route_failure.clone(),
            })
            .collect();
        let verdict = match &outcome.result {
            Ok(result) => Verdict::Returned {
                result: result.into(),
            },
            Err(failure) => Verdict::NoResult {
                failure: failure.into(),
            },
        };
        Self { agents, verdict }
    }
}

impl From<&decision::WorkEnd> for WorkEnd {
    fn from(end: &decision::WorkEnd) -> Self {
        match end {
            decision::WorkEnd::Deadline => Self::Deadline,
            decision::WorkEnd::Finalized => Self::Finalized,
            decision::WorkEnd::AgentExited(status) => Self::AgentExited { status: *status },
            decision::WorkEnd::AgentFailed(reason) => Self::AgentFailed {
                reason: reason.clone(),
            },
        }
    }
}

impl From<&decision::Failure> for Failure {
    fn from(failure: &decision::Failure) -> Self {
        match failure {
            decision::Failure::Timeout => Self::Timeout,
            decision::Failure::Error(reason) => Self::Error {
                reason: reason.clone(),
            },
        }
    }
}

impl From<&decision::Submission> for Submission {
    fn from(submission: &decision::Submission) -> Self {
        let decision::Submission { payload, finalized } = submission;
        let PayloadRef { size, digest } = payload;
        Self {
            payload: Payload {
                size: *size,
                digest: digest.clone(),
            },
            finalized: *finalized,
        }
    }
}

impl From<&CallResult> for Returned {
    fn from(result: &CallResult) -> Self {
        let values = result.values().iter();
        let values = values.map(|(name, value)| Shown {
            name: name.clone(),
            value: value.clone(),
        });
        Self {
            values: values.collect(),
        }
    }
}
