//! Cleanup after the driver has released its run.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::time::SystemTime;

use provider::{RunTag, SandboxId, Sweep, Undeleted, UnixTime};
use schema::ir::Name;
use serde_json::{Map, Value};
use stdx::Context;

use super::claim::{self, Claim, Ownership};
use super::ending::{self, Cleanup, State};
use super::{Record, replace, sockets, write_json};
use crate::System;
use crate::read_error::read_optional;
use crate::record::reaps::{self, REAPS};
use crate::sandbox::sweep::{Action, Release, SweepReport};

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
        let state = State::read(&self.dir)?;
        let lost = state.is_none();
        let marked = lost.then(|| {
            let outcome = crate::record::lost();
            write_json(&System, &self.dir, "outcome.json", &outcome)
        });
        let with_outcome_error = |error: String| match &marked {
            Some(Err(write)) => format!("{write}; {error}"),
            _ => error,
        };
        let declared = self.reports().map_err(with_outcome_error)?;
        let (mut journal, undeleted) = self.recover_claims().map_err(with_outcome_error)?;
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
        let after =
            |name: &Name, ids: &[SandboxId], result: &_| self.note_reaped(name, ids, result);
        let sweep = sweep(
            providers.iter().copied(),
            &run,
            &undeleted,
            |claim| journal.persist(claim),
            after,
        );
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
        if complete && state.as_ref().is_some_and(State::pending) {
            ending::swept(&self.dir)?;
        }
        Ok(Reaped {
            sandboxes: sweep.listed,
            ended: sweep.ended,
            sockets,
            lost,
            failed,
        })
    }

    /// Whether the record holds a verdict, with cleanup complete and every recorded
    /// sandbox deleted. A late create can still appear after the last sweep.
    pub fn ended_clean(&self) -> Result<bool, String> {
        let complete = matches!(
            State::read(&self.dir)?,
            Some(State::Finished {
                cleanup: Cleanup::Complete
            })
        );
        Ok(complete && self.undeleted()?.is_empty())
    }

    fn recover_claims(
        &self,
    ) -> Result<(claim::Journal<claim::Disk<'static, System>>, Vec<Ownership>), String> {
        let snapshot = claim::recover(&self.dir)?;
        let journal = claim::Disk::open(&System, &self.dir, snapshot.writer(&self.id))?;
        let reaped = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        Ok((
            journal,
            Ownership::outstanding(&self.id, snapshot, &reaped)?,
        ))
    }

    pub(super) fn undeleted(&self) -> Result<Vec<Ownership>, String> {
        let reaped = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        Ownership::outstanding(&self.id, claim::snapshot(&self.dir)?, &reaped)
    }

    fn note_reaped(
        &self,
        provider: &Name,
        ids: &[SandboxId],
        deleted: &Result<(), Undeleted>,
    ) -> Result<(), String> {
        let at = UnixTime::of(SystemTime::now())?.since_epoch();
        let previous = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        let Some(text) = reaps::append(&self.id, previous, at, provider, ids, deleted)? else {
            return Ok(());
        };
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

fn sweep<'p>(
    providers: impl IntoIterator<Item = (&'p Name, &'p dyn Sweep)>,
    run: &RunTag,
    known: &[Ownership],
    mut remember: impl FnMut(&Claim) -> Result<(), String>,
    after: impl Fn(&Name, &[SandboxId], &Result<(), Undeleted>) -> Result<(), String>,
) -> SweepReport {
    let mut report = SweepReport::new();
    for (name, provider) in providers {
        let mut release = Release::new(
            name,
            known.iter().filter(|item| item.provider() == name).cloned(),
        );
        loop {
            match release.action() {
                Action::List => release.listed(provider.list(run)),
                Action::Locate(launch) => release.located(provider.locate(run, &launch.name)),
                Action::Confirm(claim) => {
                    let result = claim
                        .operation()
                        .ok_or_else(|| "a pending claim has no operation".to_owned())
                        .and_then(|operation| provider.confirm(run, &claim.id, operation));
                    release.checked(result);
                }
                Action::Persist(claim) => release.checked(remember(claim)),
                Action::Delete(ids) => release.deleted(provider.delete(run, ids)),
                Action::Record { ids, deleted } => release.checked(after(name, ids, deleted)),
                Action::Done => break,
            }
        }
        release.finish(&mut report);
    }
    report
}
