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
#[cfg(all(target_os = "linux", feature = "live"))]
pub(super) use payload::PayloadRead;
pub(super) use payload::{read as read_payload, reference};

const RECORD_VERSION: &str = "pumpkin.record/v2";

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
    Failed,
    Interrupted,
}

impl State {
    pub(crate) fn parse(path: &Path, value: &Value) -> Result<Self, String> {
        Self::deserialize(value)
            .map_err(|error| format!("{} doesn't read: {error}", path.display()))
    }

    pub(crate) fn pending(&self) -> bool {
        matches!(
            self,
            Self::Finished {
                cleanup: Cleanup::Pending
            }
        )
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
    let state: State = serde_json::from_slice(outcome).context("outcome.json")?;
    Ok(!state.pending() && claim::Ownership::outstanding(run, journal()?, reaped)?.is_empty())
}

pub(crate) fn lost() -> Value {
    json!({"state":"failed","reason":"its driver ended without an outcome"})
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
    if !State::parse(path, &published)?.pending() {
        return Err(format!(
            "{} already holds the run's final report",
            path.display()
        ));
    }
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
        State::Failed => Some(recorded["reason"].take()),
        State::Interrupted => Some(recorded["signal"].take()),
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
    pub(super) path: PathBuf,
    pub(super) reference: PayloadRef,
}

impl Stored {
    pub(super) fn in_dir(dir: &Path, reference: PayloadRef) -> Self {
        Self {
            path: dir.join(reference.digest.hex()),
            reference,
        }
    }
}
