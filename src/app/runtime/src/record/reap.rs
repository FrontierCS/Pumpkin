//! Cleanup after the driver has released its run.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use provider::{Found, RunTag, SandboxId, Sweep, UnixTime};
use schema::ir::Name;
use serde_json::{Map, Value, json};
use stdx::Context;

use super::ending::State;
use super::{Lasts, Record, replace, sockets, write_json};
use crate::log;
use crate::record::read_error::{ReadError, form, read_optional};
use crate::sandbox::sweep;

const LOST: &str = "its driver ended without an outcome";

// A later reap must skip deletions already confirmed, even when the
// original sandbox record still says the sandbox exists.
const REAPS: &str = "reaps.jsonl";

/// What [`Record::reap`] deleted.
#[derive(Debug)]
pub struct Reaped {
    /// The sandboxes that each provider it was given still listed, by the provider's name, now
    /// deleted.
    pub sandboxes: Vec<(Name, Vec<SandboxId>)>,
    pub ended: Vec<(Name, SandboxId, Found)>,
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
            write_json(&self.dir, "outcome.json", &outcome)
        });
        let with_outcome_error = |error: String| match &marked {
            Some(Err(write)) => format!("{write}; {error}"),
            _ => error,
        };
        let declared = self.reports().map_err(with_outcome_error)?;
        let undeleted = undeleted(&self.dir).map_err(with_outcome_error)?;
        let reached = |name: &Name| providers.iter().any(|(on, _)| *on == name);
        let known: Vec<_> = undeleted.iter().map(|it| it.sandbox.clone()).collect();
        for (name, id) in &known {
            if !declared.contains_key(name) && !reached(name) {
                return Err(with_outcome_error(format!(
                    "sandbox {} names an unavailable provider `{name}` missing from provider.json",
                    id.as_str()
                )));
            }
        }
        let now = UnixTime::of(SystemTime::now()).map_err(with_outcome_error)?;
        let starts_for = |name: &Name, id: &SandboxId| {
            let mut undeleted = undeleted.iter();
            let it = undeleted.find(|it| it.sandbox.0 == *name && it.sandbox.1 == *id)?;
            Some(it.starting_until?.since(now)).filter(|left| !left.is_zero())
        };
        let after = |name: &Name, id: &SandboxId, went: &Result<Found, String>| match went {
            Ok(_) => self.note_reaped(name, id, starts_for(name, id)),
            Err(_) => Ok(()),
        };
        let sweep = sweep(
            providers.iter().copied(),
            &run,
            &known,
            after,
            &|_, _, _| {},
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
        Ok(Reaped {
            sandboxes: sweep.listed,
            ended: sweep.ended,
            sockets,
            lost,
            failed,
        })
    }

    /// Not while its create may go on, as more of it may come, whatever its delete found.
    fn note_reaped(
        &self,
        provider: &Name,
        id: &SandboxId,
        starting: Option<Duration>,
    ) -> Result<(), String> {
        let id = id.as_str();
        if let Some(left) = starting {
            return Err(format!(
                "the driver died as provider `{provider}` started {id}, so more of it may come for \
                 another {} s: reap again after that",
                left.as_secs() + 1
            ));
        }
        let at = log::nanos(UnixTime::of(SystemTime::now())?.since_epoch());
        let line = json!({ "at_ns": at, "provider": provider, "id": id, "reaped": "removed" });
        let mut text = read_optional(&self.dir.join(REAPS))?.unwrap_or_default();
        text.extend_from_slice(format!("{line}\n").as_bytes());
        replace(&self.dir, REAPS, &text, Lasts::Synced)
    }

    pub fn leaves(&self, name: &Name) -> Result<bool, String> {
        let undeleted = undeleted(&self.dir)?;
        Ok(undeleted.iter().any(|it| it.sandbox.0 == *name))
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

pub fn receipts(root: &Path) -> Result<Vec<Value>, ReadError> {
    let path = root.join(REAPS);
    let receipts = read_optional(&path)?.unwrap_or_default();
    let receipts = serde_json::Deserializer::from_slice(&receipts).into_iter();
    receipts
        .collect::<Result<_, _>>()
        .map_err(form(path.display()))
}

pub fn confirmed(receipts: &[Value], sandbox: &Value) -> bool {
    sandbox["delete"]["state"] == "deleted"
        || receipts.iter().any(|receipt| {
            let same = |field: &str| receipt[field] == sandbox[field];
            receipt["reaped"] == "removed" && same("provider") && same("id")
        })
}

pub struct Undeleted {
    sandbox: (Name, SandboxId),
    starting_until: Option<UnixTime>,
}

pub fn undeleted(root: &Path) -> Result<Vec<Undeleted>, String> {
    let receipts = receipts(root)?;
    let mut undeleted = Vec::new();
    for dir in sandbox_dirs(root)? {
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
        if confirmed(&receipts, &sandbox) {
            continue;
        }
        let until = sandbox["starting_until_unix_ns"].as_str();
        let until = until.map(str::parse).transpose().context(path.display())?;
        undeleted.push(Undeleted {
            sandbox: (provider, SandboxId::from(id.to_owned())),
            starting_until: until.map(|ns| UnixTime::after_epoch(Duration::from_nanos(ns))),
        });
    }
    Ok(undeleted)
}
