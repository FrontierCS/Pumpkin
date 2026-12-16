use std::path::{Path, PathBuf};

use decision::{Outcome, PayloadRef};
use schema::workflow::Workflow;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stdx::Context as _;

use crate::log;

pub(super) mod claim;
#[cfg(all(target_os = "linux", feature = "live"))]
mod disk;
mod payload;
pub(crate) mod reaps;
pub(crate) mod replace;

#[cfg(all(target_os = "linux", feature = "live"))]
pub use disk::*;
pub(super) use payload::{Payload, read as read_payload, reference};

const RECORD_VERSION: &str = "pumpkin.record/v2";
const UNRECORDED: &str = "unrecorded_sandboxes";
const UNRECORDED_CHECKSUM: &str = "unrecorded_checksum";

pub(super) fn header(pumpkin: &Value, args: &[String]) -> Value {
    json!({ "record_version": RECORD_VERSION, "pumpkin": pumpkin, "args": args })
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cleanup {
    #[default]
    Complete,
    Pending,
}

/// Reaping and pruning must work even for a build whose verdict we cannot read.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum State {
    Finished {
        #[serde(default)]
        cleanup: Cleanup,
    },
    Failed {
        #[serde(default)]
        cleanup: Cleanup,
    },
    Interrupted {
        #[serde(default)]
        cleanup: Cleanup,
    },
}

impl State {
    fn parse(path: &Path, value: &Value) -> Result<Self, String> {
        let state = Self::deserialize(value)
            .map_err(|error| format!("{} doesn't read: {error}", path.display()))?;
        if !state.pending()
            && (value.get(UNRECORDED).is_some() || value.get(UNRECORDED_CHECKSUM).is_some())
        {
            return Err(format!(
                "{} has unrecorded sandboxes without pending cleanup",
                path.display()
            ));
        }
        Ok(state)
    }

    pub(crate) fn pending(&self) -> bool {
        match self {
            Self::Finished { cleanup }
            | Self::Failed { cleanup }
            | Self::Interrupted { cleanup } => matches!(cleanup, Cleanup::Pending),
        }
    }
}

/// A client can reuse a copy offline and a controller can release its copy
/// only once the outcome and the cleanup receipts agree.
pub fn settled(
    run: &str,
    outcome: Option<&[u8]>,
    journal: impl FnOnce() -> Result<ownership::Snapshot, String>,
    reaped: &[u8],
) -> Result<bool, String> {
    let Some(outcome) = outcome else {
        return Ok(false);
    };
    let value = serde_json::from_slice(outcome).context(replace::OUTCOME)?;
    let state = State::parse(Path::new(replace::OUTCOME), &value)?;
    Ok(!state.pending() && claim::Ownership::outstanding(run, journal()?, reaped)?.is_empty())
}

pub(crate) fn lost() -> Value {
    json!({
        "state": "failed",
        "reason": "its driver ended without an outcome",
        "cleanup": Cleanup::Pending,
    })
}

pub(crate) fn publication(workflow: &Workflow, result: &Outcome) -> Result<Vec<u8>, String> {
    let mut value = log::outcome_json(workflow, Ok(result));
    value["cleanup"] = json!(Cleanup::Pending);
    let mut bytes = serde_json::to_vec_pretty(&value).context("encoding the verdict")?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// A published verdict is immutable. Only accounting and cleanup status
/// can change when the driver finishes.
pub(crate) fn final_report(
    path: &Path,
    published: Option<Value>,
    mut recorded: Value,
) -> Result<Value, String> {
    let Some(mut published) = published else {
        return Ok(recorded);
    };
    let State::Finished {
        cleanup: Cleanup::Pending,
    } = State::parse(path, &published)?
    else {
        return Err(format!(
            "{} already holds the run's final report",
            path.display()
        ));
    };
    let error = match State::parse(path, &recorded)? {
        State::Finished { .. } => {
            if published["verdict"] != recorded["verdict"]
                || published["agents"] != recorded["agents"]
            {
                return Err(format!(
                    "{} holds a different published verdict",
                    path.display()
                ));
            }
            None
        }
        State::Failed { .. } => Some(recorded["reason"].take()),
        State::Interrupted { .. } => Some(recorded["signal"].take()),
    };
    completion(&mut published, error)?;
    for field in ["usage", "driver"] {
        if let Some(value) = recorded.get_mut(field) {
            published[field] = value.take();
        }
    }
    Ok(published)
}

pub(crate) fn completion(value: &mut Value, error: Option<Value>) -> Result<(), String> {
    let fields = value.as_object_mut().ok_or("expected an outcome object")?;
    if let Some(why) = error {
        fields.insert("cleanup_error".into(), why);
    } else {
        fields.remove("cleanup");
    }
    Ok(())
}

pub(super) struct Stored {
    path: PathBuf,
    reference: PayloadRef,
}

impl Stored {
    pub(super) fn in_dir(dir: &Path, reference: PayloadRef) -> Self {
        Self {
            path: dir.join(reference.digest.hex()),
            reference,
        }
    }
}
