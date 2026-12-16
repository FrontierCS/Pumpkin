//! How a run ended, as its `outcome.json` says, read in full or as far as its state alone.

use std::collections::BTreeMap;
use std::path::Path;
use std::{fs, io};

use provider::SandboxId;
use schema::ir::{Name, Sha256Digest};
use serde::Deserialize;
use serde_json::Value;
use stdx::Context as _;

use super::atomic::OUTCOME;
use super::{Record, write_json};
use crate::log::{self, outcome};
use crate::read_error::{ReadError, form, read_optional};
use crate::record::{Cleanup, State, UNRECORDED, UNRECORDED_CHECKSUM};
use crate::{Host, Stopped, record};

#[derive(Clone, Copy)]
pub(super) enum Driver {
    Live,
    Released,
}

impl Record {
    /// A copy can be reused offline once it has an outcome and no pending cleanup.
    /// A reap can mark a lost run as failed or add deletion receipts to a stopped run.
    pub fn settled_copy(&self) -> Result<bool, String> {
        let outcome = read_optional(&self.dir.join(OUTCOME))?;
        self.settled_from(outcome.as_deref())
    }

    fn settled_from(&self, outcome: Option<&[u8]>) -> Result<bool, String> {
        let reaped = read_optional(&self.dir.join(record::reaps::REAPS))?;
        record::settled(
            &self.id,
            outcome,
            || record::claim::snapshot(&self.dir).map_err(String::from),
            reaped.as_deref().unwrap_or_default(),
        )
    }

    /// Match the exact outcome shown to the caller against the cleanup receipts.
    pub fn pending_cleanup(&self, bytes: &[u8]) -> Result<Option<String>, String> {
        #[derive(Deserialize)]
        struct Report {
            #[serde(default)]
            cleanup: Cleanup,
            cleanup_error: Option<String>,
        }
        if self.settled_from(Some(bytes))? {
            return Ok(None);
        }
        let report: Report = serde_json::from_slice(bytes).context(OUTCOME)?;
        Ok(match report.cleanup {
            Cleanup::Complete => Some("the record still shows outstanding sandboxes".to_owned()),
            Cleanup::Pending => Some(
                report
                    .cleanup_error
                    .unwrap_or_else(|| "the driver ended without confirming cleanup".to_owned()),
            ),
        })
    }
}

pub(crate) fn finish(host: &impl Host, dir: &Path, recorded: Value) -> Result<(), String> {
    let path = dir.join(OUTCOME);
    let report = record::final_report(&path, read_outcome(&path)?, recorded)?;
    write_json(host, dir, OUTCOME, &report)
}

fn report(dir: &Path) -> Result<Value, String> {
    let path = dir.join(OUTCOME);
    read_outcome(&path)?.ok_or_else(|| format!("{} disappeared during cleanup", path.display()))
}

pub(super) type Unrecorded = BTreeMap<Name, Vec<String>>;

fn checksum(run: &str, missed: &Unrecorded) -> Result<Sha256Digest, String> {
    let bytes = serde_json::to_vec(&(run, missed)).context(UNRECORDED)?;
    Ok(record::reference(&bytes).digest)
}

pub(super) fn remember(dir: &Path, run: &str, missed: &Unrecorded) -> Result<(), String> {
    let mut value = report(dir)?;
    let fields = value.as_object_mut().ok_or("expected an outcome object")?;
    fields.insert("cleanup".into(), serde_json::json!(Cleanup::Pending));
    fields.insert(UNRECORDED.into(), serde_json::json!(missed));
    fields.insert(
        UNRECORDED_CHECKSUM.into(),
        serde_json::json!(checksum(run, missed)?),
    );
    write_json(&crate::System, dir, OUTCOME, &value)
}

pub(super) fn restore(
    dir: &Path,
    run: &str,
    mut save: impl FnMut(&Name, SandboxId) -> Result<(), String>,
) -> Result<bool, String> {
    let mut value = report(dir)?;
    let fields = value.as_object_mut().ok_or("expected an outcome object")?;
    let (ids, digest) = match (
        fields.remove(UNRECORDED),
        fields.remove(UNRECORDED_CHECKSUM),
    ) {
        (None, None) => return Ok(false),
        (Some(ids), Some(digest)) => (ids, digest),
        _ => return Err("incomplete unrecorded sandbox list or checksum".into()),
    };
    let missed: Unrecorded = serde_json::from_value(ids).context(UNRECORDED)?;
    let saved: Sha256Digest = serde_json::from_value(digest).context(UNRECORDED_CHECKSUM)?;
    if saved != checksum(run, &missed)? {
        return Err("invalid unrecorded sandbox checksum".into());
    }
    for (name, ids) in missed {
        for id in ids {
            save(&name, id.into())?;
        }
    }
    // Transfer the IDs to durable slots before a deletion can leave a removal
    // receipt. Replaying a stale ID after that could target a later allocation.
    write_json(&crate::System, dir, OUTCOME, &value)?;
    Ok(true)
}

pub(super) fn swept(dir: &Path) -> Result<(), String> {
    let mut value = report(dir)?;
    record::completion(&mut value, None)?;
    write_json(&crate::System, dir, OUTCOME, &value)
}

impl State {
    pub(super) fn read(dir: &Path) -> Result<Option<Self>, ReadError> {
        let path = dir.join(OUTCOME);
        let Some(outcome) = read_outcome(&path)? else {
            return Ok(None);
        };
        let state = Self::parse(&path, &outcome).map_err(ReadError::Form)?;
        Ok(Some(state))
    }
}

/// How a run ended, as its record says. A variant's sentence reads after the run's id, as in
/// `<id> failed: <reason>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// It finished with the result that its final call returned. `values` are the values the
    /// result shows, each by its name, in their order.
    Returned { values: Vec<(Name, Value)> },
    /// It finished without a result because the final call gave none:
    /// `finished without a result: <why>`.
    NoResult(String),
    /// It stopped without an outcome, as the `Stopped`'s words say.
    Stopped(Stopped),
    /// Its driver ended without an outcome.
    Lost,
}

/// The `outcome.json` at `path`, parsed; `None` while there is none.
pub(super) fn read_outcome(path: &Path) -> Result<Option<Value>, ReadError> {
    let Some(bytes) = read_optional(path)? else {
        return Ok(None);
    };
    let outcome = serde_json::from_slice(&bytes).map_err(form(path.display()))?;
    Ok(Some(outcome))
}

/// A pending verdict is final for readers once the driver releases the lock.
pub(super) fn read(dir: &Path, driver: Driver) -> Result<Option<Ending>, ReadError> {
    let path = dir.join(OUTCOME);
    let Some(value) = read_outcome(&path)? else {
        return Ok(None);
    };
    if matches!(driver, Driver::Live)
        && State::parse(&path, &value)
            .map_err(ReadError::Form)?
            .pending()
    {
        return Ok(None);
    }
    let ended = outcome::Ended::deserialize(value).map_err(unread(&path))?;
    let ending = match ended {
        outcome::Ended::Finished(outcome) => match outcome.verdict {
            outcome::Verdict::Returned { result } => Ending::Returned {
                values: result.values(),
            },
            outcome::Verdict::NoResult { failure } => failed_final(failure, dir),
        },
        outcome::Ended::Failed { reason } => Ending::Stopped(Stopped::Failed(reason)),
        outcome::Ended::Interrupted { signal } => Ending::Stopped(Stopped::Interrupted(signal)),
    };
    Ok(Some(ending))
}

fn unread(path: &Path) -> impl Fn(serde_json::Error) -> ReadError {
    |error| ReadError::Form(format!("{} doesn't read: {error}", path.display()))
}

fn failed_final(failure: outcome::Failure, dir: &Path) -> Ending {
    let failure = match failure {
        outcome::Failure::Timeout => "timeout".to_owned(),
        outcome::Failure::Error { reason } => format!("error: {reason}"),
    };
    let logs = match log::final_call(dir) {
        Ok(job) => logs(&dir.join(format!("jobs/{job}/log"))),
        Err(error) => format!("its commands' logs can't be found: {error}"),
    };
    Ending::NoResult(format!(
        "finished without a result: the final call gave none ({failure}); {logs}"
    ))
}

/// Where the final call's commands' logs are, `logs`, as its record has them: a call that ran no
/// command, as one whose target never started, has none.
fn logs(logs: &Path) -> String {
    match fs::symlink_metadata(logs) {
        Ok(_) => format!("its commands' logs are in {}", logs.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => "it ran no command".to_owned(),
        Err(error) => format!("its commands' logs can't be read: {error}"),
    }
}
