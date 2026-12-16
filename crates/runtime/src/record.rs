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
pub(crate) struct Status {
    state: State,
    #[serde(default)]
    cleanup: Cleanup,
    cleanup_error: Option<String>,
    unrecorded_sandboxes: Option<serde::de::IgnoredAny>,
    unrecorded_checksum: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Finished,
    Failed,
    Interrupted,
}

impl Status {
    fn parse(path: &Path, value: &Value) -> Result<Self, String> {
        Self::deserialize(value)
            .map_err(|error| format!("{} doesn't read: {error}", path.display()))?
            .checked(path)
    }

    fn checked(self, path: &Path) -> Result<Self, String> {
        if !self.pending()
            && (self.unrecorded_sandboxes.is_some() || self.unrecorded_checksum.is_some())
        {
            return Err(format!(
                "{} has unrecorded sandboxes without pending cleanup",
                path.display()
            ));
        }
        Ok(self)
    }

    pub(crate) fn pending(&self) -> bool {
        matches!(self.cleanup, Cleanup::Pending)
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
    Ok(pending_cleanup(run, outcome, journal, reaped)?.is_none())
}

fn pending_cleanup(
    run: &str,
    outcome: Option<&[u8]>,
    journal: impl FnOnce() -> Result<ownership::Snapshot, String>,
    reaped: &[u8],
) -> Result<Option<String>, String> {
    let Some(outcome) = outcome else {
        return Ok(Some("the driver left no outcome".to_owned()));
    };
    let state = serde_json::from_slice::<Status>(outcome)
        .context(replace::OUTCOME)?
        .checked(Path::new(replace::OUTCOME))?;
    if state.pending() {
        return Ok(Some(state.cleanup_error.unwrap_or_else(|| {
            "the driver ended without confirming cleanup".to_owned()
        })));
    }
    let outstanding = claim::Ownership::outstanding(run, journal()?, reaped)?;
    Ok(
        (!outstanding.is_empty())
            .then(|| "the record still shows outstanding sandboxes".to_owned()),
    )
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
    let Status {
        state: State::Finished,
        cleanup: Cleanup::Pending,
        ..
    } = Status::parse(path, &published)?
    else {
        return Err(format!(
            "{} already holds the run's final report",
            path.display()
        ));
    };
    let error = match Status::parse(path, &recorded)?.state {
        State::Finished => {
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
