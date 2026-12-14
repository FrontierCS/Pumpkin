//! Resolve uncertain creations before releasing a run's resources.

use std::collections::{BTreeMap, VecDeque};
use std::mem;

use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use stdx::Context;

use crate::failed_also;
use crate::record::claim::{Claim, Launch, Ownership};

#[derive(Default)]
pub(crate) struct SweepReport {
    /// Only providers whose list, deletes and receipts all succeeded.
    pub(crate) listed: Vec<(Name, Vec<SandboxId>)>,
    pub(crate) ended: Vec<(Name, SandboxId)>,
    failures: Vec<String>,
}

impl SweepReport {
    pub(crate) fn result(&self) -> Result<(), String> {
        if self.failures.is_empty() {
            Ok(())
        } else {
            Err(self.failures.join("; "))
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
}

pub(crate) struct Step<'a, P> {
    pub(crate) name: &'a Name,
    pub(crate) provider: P,
    pub(crate) action: &'a Action,
}

struct Provider<P> {
    name: Name,
    handle: P,
    claims: VecDeque<Ownership>,
    unlisted: Vec<SandboxId>,
    listing: Result<Vec<SandboxId>, String>,
}

pub(crate) struct Release<P> {
    providers: VecDeque<Provider<P>>,
    current: usize,
    action: Action,
    unresolved: bool,
    report: SweepReport,
}

impl<P: Copy> Release<P> {
    pub(crate) fn new<'a>(
        providers: impl IntoIterator<Item = (&'a Name, P)>,
        known: Vec<Ownership>,
    ) -> Self {
        let mut positions = BTreeMap::new();
        let mut pending = VecDeque::new();
        for (name, handle) in providers {
            positions.insert(name, pending.len());
            pending.push_back(Provider {
                name: name.clone(),
                handle,
                claims: VecDeque::new(),
                unlisted: Vec::new(),
                listing: Ok(Vec::new()),
            });
        }
        let mut unresolved = false;
        for item in known {
            let provider = positions.get(item.provider()).map(|&i| &mut pending[i]);
            match item {
                Ownership::Assigned(claim) if claim.pending_slot().is_none() => {
                    if let Some(provider) = provider {
                        provider.unlisted.push(claim.id);
                    }
                }
                item => match provider {
                    Some(provider) => provider.claims.push_back(item),
                    None => unresolved = true,
                },
            }
        }
        Self {
            providers: pending,
            current: 0,
            action: Action::List,
            unresolved,
            report: SweepReport::default(),
        }
    }

    pub(crate) fn step(&self) -> Option<Step<'_, P>> {
        let provider = self.providers.get(self.current)?;
        Some(Step {
            name: &provider.name,
            provider: provider.handle,
            action: &self.action,
        })
    }

    pub(crate) fn listed(&mut self, result: Result<Vec<SandboxId>, String>) {
        assert!(matches!(self.action, Action::List));
        let provider = &mut self.providers[self.current];
        provider.listing = result.context(format_args!(
            "listing the run's sandboxes on provider `{}` failed",
            provider.name
        ));
        self.next_claim();
    }

    fn next_claim(&mut self) {
        if let Some(item) = self.providers[self.current].claims.pop_front() {
            self.action = match item {
                Ownership::Launch(launch) => Action::Locate(launch),
                Ownership::Assigned(claim) if claim.confirmed() => Action::Persist(claim),
                Ownership::Assigned(claim) => Action::Confirm(claim),
            };
            return;
        }
        self.current += 1;
        if self.current == self.providers.len() {
            self.current = 0;
            self.next_delete();
        } else {
            self.action = Action::List;
        }
    }

    pub(crate) fn located(&mut self, result: Result<SandboxId, String>) {
        let Action::Locate(launch) = mem::replace(&mut self.action, Action::List) else {
            unreachable!("only an unresolved launch needs a provider id")
        };
        match result {
            Ok(id) => self.action = Action::Persist(launch.located(id)),
            Err(why) => self.pending(format!(
                "launch `{}` is still pending on {}: {why}",
                launch.name, launch.provider
            )),
        }
    }

    pub(crate) fn checked(&mut self, result: Result<(), String>) {
        match mem::replace(&mut self.action, Action::List) {
            Action::Confirm(claim) if result.is_ok() => self.action = Action::Persist(claim),
            Action::Confirm(claim) | Action::Persist(claim) => match result {
                Ok(()) => {
                    self.providers[self.current].unlisted.push(claim.id);
                    self.next_claim();
                }
                Err(why) => self.pending(format!(
                    "sandbox {} is still pending on {}: {why}",
                    claim.id.as_str(),
                    claim.provider
                )),
            },
            Action::Record { deleted, .. } => self.finish_delete(deleted, result),
            _ => unreachable!("only a confirmation or receipt can be checked"),
        }
    }

    fn pending(&mut self, error: String) {
        self.unresolved = true;
        self.report.failures.push(error);
        self.next_claim();
    }

    // Different provider names can share one inventory. Until every claim
    // is durable, a listing can include another provider's only evidence.
    fn next_delete(&mut self) {
        while let Some(provider) = self.providers.front_mut() {
            if self.unresolved
                && let Ok(listed) = &mut provider.listing
            {
                listed.retain(|id| provider.unlisted.contains(id));
            }
            // Delete checks ownership independently, even if the provider could not list.
            let listed = provider.listing.as_deref().unwrap_or_default();
            provider.unlisted.retain(|id| !listed.contains(id));
            if !listed.is_empty() || !provider.unlisted.is_empty() {
                self.action =
                    Action::Delete(listed.iter().chain(&provider.unlisted).cloned().collect());
                return;
            }
            self.finish_provider(Ok(()));
        }
    }

    pub(crate) fn deleted(&mut self, result: Result<(), Undeleted>) {
        let Action::Delete(ids) = mem::replace(&mut self.action, Action::List) else {
            unreachable!("a deletion result answers a delete")
        };
        // A record without outstanding IDs can be pruned. Keep them for
        // another sweep until a successful list rules out unknown sandboxes.
        if self.providers[0].listing.is_ok() {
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
            self.providers[0].name
        ));
        self.finish_provider(failed_also(deleted, recorded));
        self.next_delete();
    }

    fn finish_provider(&mut self, result: Result<(), String>) {
        let Some(provider) = self.providers.pop_front() else {
            unreachable!("only a listed provider can finish")
        };
        match failed_also(provider.listing, result) {
            Ok(listed) => {
                self.report.ended.extend(
                    provider
                        .unlisted
                        .into_iter()
                        .map(|id| (provider.name.clone(), id)),
                );
                self.report.listed.push((provider.name, listed));
            }
            Err(error) => self.report.failures.push(error),
        }
    }

    pub(crate) fn finish(&mut self) -> SweepReport {
        assert!(self.providers.is_empty());
        mem::take(&mut self.report)
    }
}
