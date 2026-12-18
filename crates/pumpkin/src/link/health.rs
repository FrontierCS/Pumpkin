//! Health check request and answer over the controller link.

use std::io;

use controller_link::stream::Unanswered;
use engine::prune::Disk;
use serde::{Deserialize, Serialize};

use super::{Ask, Link, Request};

#[derive(Serialize, Deserialize)]
pub(crate) struct HealthRequest {}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HealthHead {
    Health(Health),
}

impl Request for HealthRequest {
    type Answer = Health;
    type Head = HealthHead;

    fn ask(self) -> Ask {
        Ask::Health(self)
    }

    fn sent(health: Health) -> io::Result<(HealthHead, Vec<u8>)> {
        Ok((HealthHead::Health(health), Vec::new()))
    }

    fn received(head: HealthHead, _: &mut Link) -> Result<Health, Unanswered> {
        let HealthHead::Health(health) = head;
        Ok(health)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HealthDisks {
    Shared(Disk),
    Split { records: Disk, engine: Disk },
}

/// The controller's uptime, disk usage and drain status.
/// It judges nothing: it reads the same whether or not the controller can run a job.
#[derive(Serialize, Deserialize)]
pub(crate) struct Health {
    pub(crate) up_seconds: u64,
    pub(crate) disks: HealthDisks,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) drain: Option<HealthDrain>,
}

/// Wire drain state in [`Health`]; omits `deny_unknown_fields` for forward compatibility.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HealthDrain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

impl HealthDrain {
    /// Sanitizes an untrusted wire reason into a single non-empty line for terminal output.
    pub(crate) fn single_line_reason(&self) -> Option<String> {
        let cleaned: String = self
            .reason
            .as_deref()?
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let trimmed = cleaned.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
}

impl From<crate::job::Drain> for HealthDrain {
    fn from(drain: crate::job::Drain) -> Self {
        Self {
            reason: drain.reason.map(|reason| reason.as_str().to_owned()),
        }
    }
}
