//! Cleanup after the driver has released its run.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use provider::{RunTag, SandboxId, Sweep, Undeleted, UnixTime};
use schema::ir::Name;
use serde_json::{Map, Value, json};
use stdx::Context;

use super::ending::State;
use super::{Record, replace, sockets, write_json};
use crate::read_error::read_optional;
use crate::sandbox::sweep;
use crate::{System, log};

const LOST: &str = "its driver ended without an outcome";

/// [`Record::reap`] appends one line per confirmed sandbox deletion.
///
/// A line is `{"at_ns": t, "provider": p, "id": i, "reaped": "removed"}`: at `t` nanoseconds since
/// the Unix epoch, a decimal string, as the run log gives times, the reap deleted sandbox `i` of
/// provider `p`, as `p` listed it or the record held it undeleted.
pub(super) const REAPS: &str = "reaps.jsonl";

/// What [`Record::reap`] deleted.
#[derive(Debug)]
pub struct Reaped {
    /// The sandboxes that each provider it was given still listed, by the provider's name, now
    /// deleted.
    pub sandboxes: Vec<(Name, Vec<SandboxId>)>,
    /// The sandboxes that the record held undeleted on a provider it was given, by the provider's
    /// name, which that provider no longer listed, as they had ended, now deleted with what each
    /// left there.
    pub ended: Vec<(Name, SandboxId)>,
    /// The directory of sockets removed, if there was one and every provider was swept.
    pub sockets: Option<PathBuf>,
    /// Whether the run had no outcome: the reap recorded it as failed.
    pub lost: bool,
    /// Why the sweep of each provider that failed did, if one did.
    pub failed: Option<String>,
}

impl Record {
    /// Waits for the driver and any earlier reap. Tries every supplied provider, including
    /// recorded sandboxes it cannot list. Only a successful list allows deletion receipts.
    /// A failed sweep leaves the sockets and is reported in [`Reaped::failed`]. A failed
    /// write of a lost run's outcome is reported after cleanup.
    pub fn reap(&self, providers: &[(&Name, &dyn Sweep)]) -> Result<Reaped, String> {
        let (pid, pid_path) = self.pid_file()?;
        let run = RunTag::try_from(self.id.clone()).map_err(|error| {
            format!(
                "the record {} is named by no run tag ({error}): expected a record that \
                 `pumpkin run` made",
                self.dir.display()
            )
        })?;
        pid.lock_shared().context(pid_path.display())?;
        // Reaps lock the directory so readers never mistake a reap for a live driver.
        drop(pid);
        let dir = File::open(&self.dir).context(self.dir.display())?;
        dir.lock().context(self.dir.display())?;
        let lost = State::read(&self.dir)?.is_none();
        let marked = lost.then(|| {
            let outcome = json!({ "state": "failed", "reason": LOST });
            write_json(&System, &self.dir, "outcome.json", &outcome)
        });
        let with_outcome_error = |error: String| match &marked {
            Some(Err(write)) => format!("{write}; {error}"),
            _ => error,
        };
        let declared = self.reports().map_err(with_outcome_error)?;
        let undeleted = Self::undeleted(&self.dir).map_err(with_outcome_error)?;
        let reached = |name: &Name| providers.iter().any(|(on, _)| *on == name);
        for (name, id) in &undeleted {
            if !declared.contains_key(name) && !reached(name) {
                return Err(with_outcome_error(format!(
                    "sandbox {} names an unavailable provider `{name}` missing from provider.json",
                    id.as_str()
                )));
            }
        }
        let after =
            |name: &Name, ids: &[SandboxId], result: &_| self.note_reaped(name, ids, result);
        let sweep = sweep(providers.iter().copied(), &run, &undeleted, after);
        if let Some(Err(error)) = marked {
            return crate::failed_also(Err(error), sweep.result);
        }
        let failed = sweep.result.err();
        let complete = failed.is_none() && declared.keys().all(reached);
        let sockets = sockets(&self.dir);
        let sockets = match complete.then(|| fs::remove_dir_all(&sockets)) {
            Some(Ok(())) => Some(sockets),
            None => None,
            Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => None,
            Some(Err(error)) => return Err(error).context(sockets.display()),
        };
        Ok(Reaped {
            sandboxes: sweep.listed,
            ended: sweep.ended,
            sockets,
            lost,
            failed,
        })
    }

    /// Whether the run's own end finished it, with every sandbox that the record holds deleted, so
    /// that a reap would find of it only what a create that gave up made after the end's sweep,
    /// which ends by the run's hard end ([`Creator::create`](provider::Creator::create)).
    pub fn ended_clean(&self) -> Result<bool, String> {
        let finished = match State::read(&self.dir)? {
            Some(State::Finished) => true,
            Some(State::Failed | State::Interrupted) | None => false,
        };
        Ok(finished && Self::undeleted(&self.dir)?.is_empty())
    }

    fn sandbox_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
        let mut dirs = Vec::new();
        for of in ["agents", "shared", "jobs", "leases"] {
            let path = root.join(of);
            match fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        dirs.push(entry.context(path.display())?.path());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context(path.display()),
            }
        }
        dirs.sort();
        Ok(dirs)
    }

    pub(super) fn undeleted(root: &Path) -> Result<Vec<(Name, SandboxId)>, String> {
        let reaps = root.join(REAPS);
        let reaped = read_optional(&reaps)?.unwrap_or_default();
        let reaped = String::from_utf8(reaped).context(reaps.display())?;
        let mut removed = Vec::new();
        for line in reaped.lines() {
            let line: Value = serde_json::from_str(line).context(reaps.display())?;
            if line["reaped"] == "removed" {
                let on = serde_json::from_value::<Name>(line["provider"].clone())
                    .context(reaps.display())?;
                let id = serde_json::from_value::<String>(line["id"].clone())
                    .context(reaps.display())?;
                removed.push((on, id));
            }
        }
        let mut undeleted = Vec::new();
        for dir in Self::sandbox_dirs(root)? {
            let path = dir.join("sandbox.json");
            let Some(bytes) = read_optional(&path)? else {
                continue;
            };
            let sandbox: Value = serde_json::from_slice(&bytes).context(path.display())?;
            let (Some(provider), Some(id)) = (sandbox["provider"].as_str(), sandbox["id"].as_str())
            else {
                return Err(format!(
                    "{} names no provider and id: expected a sandbox that the run created",
                    path.display()
                ));
            };
            let provider = Name::try_from(provider.to_owned()).context(path.display())?;
            if sandbox["delete"]["state"] == "deleted"
                || removed
                    .iter()
                    .any(|(on, removed_id)| *on == provider && removed_id == id)
            {
                continue;
            }
            undeleted.push((provider, SandboxId::from(id.to_owned())));
        }
        Ok(undeleted)
    }

    fn note_reaped(
        &self,
        provider: &Name,
        ids: &[SandboxId],
        deleted: &Result<(), Undeleted>,
    ) -> Result<(), String> {
        let at = log::nanos(UnixTime::of(SystemTime::now())?.since_epoch());
        let lines = ids.iter().filter_map(|id| {
            let failed = deleted.as_ref().is_err_and(|undeleted| undeleted.why(id).is_some());
            let line =
                json!({ "at_ns": at, "provider": provider, "id": id.as_str(), "reaped": "removed" });
            (!failed).then(|| format!("{line}\n"))
        });
        let lines: String = lines.collect();
        if lines.is_empty() {
            return Ok(());
        }
        let mut text = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        text.extend_from_slice(lines.as_bytes());
        // A reap is no run's, so it syncs on the machine.
        replace(&System, &self.dir, REAPS, &text)
    }

    /// What each provider that the run's roles are placed on reported of its environment, by its
    /// name: the `report` that `provider.json` holds of it, in the provider's own form; empty if
    /// the run didn't get as far as writing `provider.json`.
    pub fn provider_reports(&self) -> Result<BTreeMap<Name, Value>, String> {
        self.reports()
    }

    fn reports(&self) -> Result<BTreeMap<Name, Value>, String> {
        let path = self.dir.join("provider.json");
        let Some(bytes) = read_optional(&path)? else {
            return Ok(BTreeMap::new());
        };
        let mut root: Map<String, Value> =
            serde_json::from_slice(&bytes).context(path.display())?;
        let declarations = root.remove("providers").unwrap_or_default();
        let providers: BTreeMap<Name, Map<String, Value>> =
            serde_json::from_value(declarations).context(path.display())?;
        providers
            .into_iter()
            .map(|(name, mut declaration)| {
                let report = declaration
                    .remove("report")
                    .ok_or_else(|| format!("{} holds no `report` of `{name}`", path.display()))?;
                Ok((name, report))
            })
            .collect()
    }
}
