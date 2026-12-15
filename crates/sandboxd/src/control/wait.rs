//! A busy refusal proves the call was not charged. A missing reply
//! cannot prove that, so only a refusal permits another call.

use std::time::Duration;

use schema::sandbox::op::{CallReply, JobState, OpReply, StatusReply};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    Call,
    Retry(Duration),
    Job(u64),
}

pub enum Failure {
    BusyTimeout,
    ConnectTimeout,
    Unsent(String),
    NoReply(String),
    ReplyTimeout,
    Rejected(String),
}

impl Wait {
    pub fn job(self) -> Option<u64> {
        match self {
            Self::Job(job) => Some(job),
            Self::Call | Self::Retry(_) => None,
        }
    }

    pub fn advance(self, reply: &OpReply) -> Result<Option<Self>, String> {
        match (self, reply) {
            (
                Self::Job(job),
                OpReply::Status(StatusReply {
                    job: id,
                    state: JobState::Completed { .. } | JobState::Errored { .. },
                    ..
                }),
            ) if *id == job => Ok(None),
            (Self::Job(_), OpReply::Refused { .. }) => Ok(None),
            (Self::Job(job), _) => Err(format!("expected a terminal status for job {job}")),
            (_, OpReply::Call(CallReply::Job(admitted))) => Ok(Some(Self::Job(admitted.job))),
            (Self::Call, OpReply::Refused { busy: true, .. }) => {
                Ok(Some(Self::Retry(Duration::from_millis(100))))
            }
            (Self::Retry(delay), OpReply::Refused { busy: true, .. }) => {
                Ok(Some(Self::Retry((delay * 2).min(Duration::from_secs(2)))))
            }
            _ => Ok(None),
        }
    }

    pub fn failed(self, why: Failure) -> (u8, String) {
        use Failure::{BusyTimeout, ConnectTimeout, NoReply, Rejected, ReplyTimeout, Unsent};
        match (self, why) {
            (Self::Job(job), ConnectTimeout | ReplyTimeout) => (
                124,
                format!(
                    "wait expired after job {job} was admitted: inspect it with `sandboxctl status {job}`"
                ),
            ),
            (Self::Job(job), NoReply(message) | Unsent(message) | Rejected(message)) => (
                1,
                format!(
                    "checking job {job} failed: {message}: inspect it with `sandboxctl status {job}`"
                ),
            ),
            (_, BusyTimeout) => (
                124,
                "wait expired while the function was busy: the call was not charged".into(),
            ),
            (_, ConnectTimeout) => (
                124,
                "wait expired connecting to sandboxd: the request was not sent".into(),
            ),
            (_, ReplyTimeout) => (
                124,
                "wait expired before the reply: the call may have started".into(),
            ),
            (_, NoReply(message)) => (1, format!("{message}: the call may have started")),
            (_, Rejected(message) | Unsent(message)) => (1, message),
        }
    }
}
