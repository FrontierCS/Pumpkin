//! Cleanup after the driver has released its run.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::time::SystemTime;

use provider::{RunTag, SandboxId, Sweep, UnixTime};
use schema::ir::Name;
use serde_json::{Map, Value};
use stdx::Context;

use super::claim::{self, Ownership};
use super::{Record, ending, replace, sockets, write_json};
use crate::System;
use crate::read_error::read_optional;
use crate::record::reaps::{self, REAPS};
use crate::record::replace::OUTCOME;
use crate::record::{self, Status};
use crate::sandbox::sweep::{Action, Deletions, Release};

/// What [`Record::reap`] deleted.
#[derive(Debug)]
pub struct Reaped {
    /// The sandbox IDs whose deletion this reap confirmed and recorded, by provider.
    pub sandboxes: Vec<(Name, Vec<SandboxId>)>,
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
        let path = self.dir.join(OUTCOME);
        let saved = ending::read_outcome(&path)?;
        let lost = saved.is_none();
        let mut outcome = saved.unwrap_or_else(record::lost);
        let pending = Status::parse(&path, &outcome)?.pending();
        let marked = lost.then(|| write_json(&System, &self.dir, OUTCOME, &outcome));
        let with_outcome_error = |error: String| match &marked {
            Some(Err(write)) => format!("{write}; {error}"),
            _ => error,
        };
        let declared = self.reports().map_err(with_outcome_error)?;
        let (mut journal, undeleted) = self
            .recover_claims(&mut outcome)
            .map_err(with_outcome_error)?;
        let reached = |name: &Name| providers.iter().any(|(on, _)| *on == name);
        for item in &undeleted {
            let name = item.provider();
            let id = match item {
                Ownership::Launch(launch) => launch.name.as_str(),
                Ownership::Assigned(claim) => claim.id.as_str(),
            };
            if !declared.contains_key(name) && !reached(name) {
                return Err(with_outcome_error(format!(
                    "sandbox {id} names an unavailable provider `{name}` missing from provider.json"
                )));
            }
        }
        let mut sandboxes = Vec::new();
        let release = Release::new(providers.iter().copied(), undeleted);
        let sweep = self.sweep(&run, release, &mut journal, &mut sandboxes, &mut outcome);
        if let Some(Err(error)) = marked {
            return crate::failed_also(Err(error), sweep);
        }
        let failed = sweep.err();
        let complete = failed.is_none() && declared.keys().all(reached);
        let sockets = sockets(&self.dir);
        let sockets = match complete.then(|| fs::remove_dir_all(&sockets)) {
            Some(Ok(())) => Some(sockets),
            None => None,
            Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => None,
            Some(Err(error)) => return Err(error).context(sockets.display()),
        };
        if complete && pending {
            record::completion(&mut outcome, None)?;
            write_json(&System, &self.dir, OUTCOME, &outcome)?;
        }
        Ok(Reaped {
            sandboxes,
            sockets,
            lost,
            failed,
        })
    }

    fn recover_claims(
        &self,
        outcome: &mut Value,
    ) -> Result<(claim::Journal<claim::Disk<'static, System>>, Vec<Ownership>), String> {
        let snapshot = claim::recover(&self.dir)?;
        let mut journal = claim::Disk::open(&System, &self.dir, snapshot.writer(&self.id))?;
        let reaped = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        let mut undeleted = Ownership::outstanding(&self.id, snapshot, &reaped)?;
        let restore = |name: &Name, id| {
            let recorded = undeleted.iter().any(|item| match item {
                Ownership::Assigned(claim) => {
                    claim.known() && &claim.provider == name && claim.id == id
                }
                Ownership::Launch(_) => false,
            });
            if !recorded {
                journal.discover(name, &id)?;
            }
            Ok(())
        };
        if self.restore(outcome, restore)? {
            undeleted = Ownership::outstanding(&self.id, claim::snapshot(&self.dir)?, &reaped)?;
        }
        Ok((journal, undeleted))
    }

    fn sweep(
        &self,
        run: &RunTag,
        mut release: Release<&dyn Sweep>,
        journal: &mut claim::Journal<impl claim::Storage>,
        sandboxes: &mut Vec<(Name, Vec<SandboxId>)>,
        outcome: &mut Value,
    ) -> Result<(), String> {
        let mut remembered = Ok(());
        while let Some(step) = release.step() {
            let provider = step.provider;
            match step.action {
                Action::List => release.listed(provider.list(run)),
                Action::Locate(launch) => release.located(provider.locate(run, &launch.name)),
                Action::Confirm(claim) => {
                    let result = claim
                        .operation()
                        .ok_or_else(|| "a pending claim has no operation".to_owned())
                        .and_then(|operation| provider.confirm(run, &claim.id, operation));
                    release.checked(result);
                }
                Action::Persist(claim) => release.checked(journal.persist(claim)),
                Action::Discover(_) => {
                    let mut missed = ending::Unrecorded::new();
                    release.discover(|name, id| {
                        journal.discover(name, id).inspect_err(|_| {
                            missed
                                .entry(name.clone())
                                .or_default()
                                .push(id.as_str().to_owned());
                        })
                    });
                    if !missed.is_empty() {
                        remembered = self.remember(outcome, &missed);
                    }
                }
                Action::Delete(ids) => release.deleted(provider.delete(run, ids)),
                Action::Record(batch) => {
                    release.checked(self.note_reaped(step.name, batch, sandboxes));
                }
            }
        }
        crate::failed_also(release.finish(), remembered)
    }

    fn note_reaped(
        &self,
        provider: &Name,
        batch: &Deletions,
        sandboxes: &mut Vec<(Name, Vec<SandboxId>)>,
    ) -> Result<(), String> {
        let at = UnixTime::of(SystemTime::now())?.since_epoch();
        let previous = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        let removed = reaps::append(&self.id, previous, at, provider, batch, |text| {
            replace(&System, &self.dir, REAPS, text)
        })?;
        if !removed.is_empty() {
            sandboxes.push((provider.clone(), removed));
        }
        Ok(())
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
