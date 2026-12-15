//! How a run ended, as its `outcome.json` says, read in full or as far as its state alone.

use std::path::Path;
use std::{fs, io};

use schema::ir::Name;
use serde::Deserialize;
use serde_json::Value;

use super::atomic::OUTCOME;
use super::{Record, atomic, disk_steps, write_json};
use crate::log::{self, outcome};
use crate::read_error::{ReadError, form, read_optional};
pub(super) use crate::record::{Cleanup, State};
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
        let reaped = read_optional(&self.dir.join(record::reaps::REAPS))?;
        record::settled(
            &self.id,
            outcome.as_deref(),
            || record::claim::snapshot(&self.dir).map_err(String::from),
            reaped.as_deref().unwrap_or_default(),
        )
    }

    /// Why cleanup is still pending in these `outcome.json` bytes. A successful
    /// reap leaves the driver's original error in the record.
    pub fn pending_cleanup(bytes: &[u8]) -> Result<Option<String>, serde_json::Error> {
        #[derive(Deserialize)]
        struct Report {
            #[serde(default)]
            cleanup: Cleanup,
            cleanup_error: Option<String>,
        }
        let report: Report = serde_json::from_slice(bytes)?;
        Ok(match report.cleanup {
            Cleanup::Complete => None,
            Cleanup::Pending => Some(
                report
                    .cleanup_error
                    .unwrap_or_else(|| "the driver ended without confirming cleanup".to_owned()),
            ),
        })
    }
}

pub(crate) fn publish(host: &impl Host, dir: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic::publish(dir, bytes, disk_steps(host))
}

pub(crate) fn finish(host: &impl Host, dir: &Path, recorded: Value) -> Result<(), String> {
    let path = dir.join(OUTCOME);
    let report = record::final_report(&path, read_outcome(&path)?, recorded)?;
    write_json(host, dir, OUTCOME, &report)
}

pub(super) fn swept(dir: &Path) -> Result<(), String> {
    let path = dir.join(OUTCOME);
    let mut value = read_outcome(&path)?
        .ok_or_else(|| format!("{} disappeared during cleanup", path.display()))?;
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
