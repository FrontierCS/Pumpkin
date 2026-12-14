use std::fmt;

use schema::ir::Name;
use serde::de::{Deserializer, Error as _};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::sandbox::SandboxName;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Shown {
    pub(super) name: Name,
    pub(super) value: Value,
}

/// What a transfer does, as the log's `transfer` action names it: `put` copies the holder's tree to
/// the runner, where nothing is, `replace` does so over what is, and `get` copies the runner's tree
/// to the holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Put,
    Replace,
    Get,
}

/// A caller in the record: its agent's declared role index, or a job's number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallerName {
    Agent(usize),
    Job(u64),
}

impl From<decision::Caller> for CallerName {
    fn from(caller: decision::Caller) -> Self {
        match caller {
            decision::Caller::Agent(id) => Self::Agent(id.role().index()),
            decision::Caller::Job(job) => Self::Job(job.0),
        }
    }
}

impl From<CallerName> for SandboxName {
    fn from(caller: CallerName) -> Self {
        match caller {
            CallerName::Agent(role) => Self::Agent(role),
            CallerName::Job(job) => Self::Job(job),
        }
    }
}

impl fmt::Display for CallerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        SandboxName::from(*self).fmt(f)
    }
}

impl Serialize for CallerName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for CallerName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match SandboxName::deserialize(deserializer)? {
            SandboxName::Agent(role) => Ok(Self::Agent(role)),
            SandboxName::Job(job) => Ok(Self::Job(job)),
            SandboxName::Shared(index) => {
                Err(D::Error::custom(format!("shared-{index} is no caller")))
            }
            SandboxName::Lease(lease) => Err(D::Error::custom(format_args!(
                "lease-{lease} is no caller: expected `agent-<n>` or `job-<n>`"
            ))),
        }
    }
}
