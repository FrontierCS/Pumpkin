//! Resolve uncertain creations before releasing a run's resources.

use std::mem;

use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use stdx::Context;

use crate::failed_also;
use crate::record::claim::{Claim, Launch, Ownership};

pub(crate) struct SweepReport {
    /// Only providers whose list, deletes and receipts all succeeded.
    pub(crate) listed: Vec<(Name, Vec<SandboxId>)>,
    pub(crate) ended: Vec<(Name, SandboxId)>,
    pub(crate) result: Result<(), String>,
}

impl SweepReport {
    pub(crate) fn new() -> Self {
        Self {
            listed: Vec::new(),
            ended: Vec::new(),
            result: Ok(()),
        }
    }
}

pub(crate) enum Action {
    List,
    Locate(Launch),
    Confirm(Claim),
    Persist(Claim),
    Delete(Vec<SandboxId>),
    Record {
        ids: Vec<SandboxId>,
        deleted: Result<(), Undeleted>,
    },
    Done,
}

pub(crate) struct Release {
    name: Name,
    claims: std::vec::IntoIter<Ownership>,
    action: Action,
    listing: Result<Vec<SandboxId>, String>,
    unlisted: Vec<SandboxId>,
    failures: Vec<String>,
}

impl Release {
    pub(crate) fn new(name: &Name, known: impl IntoIterator<Item = Ownership>) -> Self {
        let mut unlisted = Vec::new();
        let mut claims = Vec::new();
        for item in known {
            if let Ownership::Assigned(claim) = &item {
                unlisted.push(claim.id.clone());
                if claim.pending_slot().is_none() {
                    continue;
                }
            }
            claims.push(item);
        }
        Self {
            name: name.clone(),
            claims: claims.into_iter(),
            action: Action::List,
            listing: Ok(Vec::new()),
            unlisted,
            failures: Vec::new(),
        }
    }

    pub(crate) fn action(&self) -> &Action {
        &self.action
    }

    pub(crate) fn listed(&mut self, result: Result<Vec<SandboxId>, String>) {
        assert!(matches!(self.action, Action::List));
        self.listing = result.context(format_args!(
            "listing the run's sandboxes on provider `{}` failed",
            self.name
        ));
        self.next_claim();
    }

    fn next_claim(&mut self) {
        if let Some(item) = self.claims.next() {
            self.action = match item {
                Ownership::Launch(launch) => Action::Locate(launch),
                Ownership::Assigned(claim) if claim.confirmed() => Action::Persist(claim),
                Ownership::Assigned(claim) => Action::Confirm(claim),
            };
            return;
        }
        // Delete checks ownership independently, even if the provider could not list.
        let listed = self.listing.as_deref().unwrap_or_default();
        self.unlisted.retain(|id| !listed.contains(id));
        self.action = if listed.is_empty() && self.unlisted.is_empty() {
            Action::Done
        } else {
            Action::Delete(listed.iter().chain(&self.unlisted).cloned().collect())
        };
    }

    pub(crate) fn located(&mut self, result: Result<SandboxId, String>) {
        let Action::Locate(launch) = mem::replace(&mut self.action, Action::Done) else {
            unreachable!("only an unresolved launch needs a provider id")
        };
        match result {
            Ok(id) => {
                self.unlisted.push(id.clone());
                self.action = Action::Persist(launch.located(id));
            }
            Err(why) => {
                // Do not erase the only evidence linking a launch to its ID.
                // Assigned IDs remain eligible through the recorded inventory.
                if let Ok(listed) = &mut self.listing {
                    listed.clear();
                }
                self.failures.push(format!(
                    "launch `{}` is still pending on {}: {why}",
                    launch.name, self.name
                ));
                self.next_claim();
            }
        }
    }

    pub(crate) fn checked(&mut self, result: Result<(), String>) {
        let claim = match mem::replace(&mut self.action, Action::Done) {
            Action::Confirm(claim) if result.is_ok() => {
                self.action = Action::Persist(claim);
                return;
            }
            Action::Confirm(claim) | Action::Persist(claim) => claim,
            Action::Record { deleted, .. } => {
                self.finish_delete(deleted, result);
                return;
            }
            _ => unreachable!("only a confirmation or receipt can be checked"),
        };
        let id = &claim.id;
        if let Err(why) = result {
            self.failures.push(format!(
                "sandbox {} is still pending on {}: {why}",
                id.as_str(),
                self.name
            ));
            if let Ok(listed) = &mut self.listing {
                listed.retain(|other| other != id);
            }
            self.unlisted.retain(|other| other != id);
        }
        self.next_claim();
    }

    pub(crate) fn deleted(&mut self, result: Result<(), Undeleted>) {
        let Action::Delete(ids) = mem::replace(&mut self.action, Action::Done) else {
            unreachable!("a deletion result answers a delete")
        };
        // A record without outstanding IDs can be pruned. Keep them for
        // another sweep until a successful list rules out unknown sandboxes.
        if self.listing.is_ok() {
            self.action = Action::Record {
                ids,
                deleted: result,
            };
        } else {
            self.finish_delete(result, Ok(()));
        }
    }

    fn finish_delete(&mut self, deleted: Result<(), Undeleted>, recorded: Result<(), String>) {
        let deleted = deleted.context(format_args!(
            "deleting the sandboxes the run left on provider `{}` failed",
            self.name
        ));
        let listing = mem::replace(&mut self.listing, Ok(Vec::new()));
        self.listing = failed_also(failed_also(listing, deleted), recorded);
    }

    pub(crate) fn finish(mut self, report: &mut SweepReport) {
        assert!(matches!(self.action, Action::Done));
        match self.listing {
            Ok(listed) => {
                report
                    .ended
                    .extend(self.unlisted.into_iter().map(|id| (self.name.clone(), id)));
                report.listed.push((self.name, listed));
            }
            Err(error) => self.failures.push(error),
        }
        if !self.failures.is_empty() {
            report.result = failed_also(
                mem::replace(&mut report.result, Ok(())),
                Err(self.failures.join("; ")),
            );
        }
    }
}
