//! Resolve uncertain creations before releasing a run's resources.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::mem;

use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use stdx::Context;

use crate::failed_also;
use crate::record::claim::{Claim, Launch, Ownership};

pub(crate) enum Action {
    List,
    Locate(Launch),
    Confirm(Claim),
    Persist(Claim),
    Discover(BTreeMap<String, BTreeSet<usize>>),
    Delete(Vec<SandboxId>),
    Record(Deletions),
}

pub(crate) struct Step<'a, P> {
    pub(crate) name: &'a Name,
    pub(crate) provider: P,
    pub(crate) action: &'a Action,
}

#[derive(Default)]
struct Assignments {
    slots: Vec<String>,
    recheck: bool,
}

pub(crate) struct Deletions {
    pub(crate) ids: Vec<SandboxId>,
    deleted: Result<(), Undeleted>,
    assigned: BTreeMap<String, Assignments>,
}

impl Deletions {
    pub(crate) fn removed(&self, id: &SandboxId) -> bool {
        !self
            .deleted
            .as_ref()
            .is_err_and(|failure| failure.why(id).is_some())
    }

    pub(crate) fn slots(&self, id: &SandboxId) -> &[String] {
        &self.assigned[id.as_str()].slots
    }
}

struct Provider<P> {
    name: Name,
    handle: P,
    claims: VecDeque<Ownership>,
    known: Vec<SandboxId>,
    assigned: BTreeMap<String, Assignments>,
    listing: Result<Vec<SandboxId>, String>,
}

impl<P> Provider<P> {
    fn assign(&mut self, claim: Claim) {
        let assigned = self
            .assigned
            .entry(claim.id.as_str().to_owned())
            .or_default();
        assigned.recheck |= claim.recheck();
        if assigned.slots.is_empty() {
            self.known.push(claim.id);
        }
        assigned.slots.push(claim.slot);
    }
}

pub(crate) struct Release<P> {
    providers: VecDeque<Provider<P>>,
    current: usize,
    action: Action,
    unresolved: bool,
    failures: Vec<String>,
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
                known: Vec::new(),
                assigned: BTreeMap::new(),
                listing: Ok(Vec::new()),
            });
        }
        let mut unresolved = false;
        for item in known {
            let provider = positions.get(item.provider()).map(|&i| &mut pending[i]);
            match item {
                Ownership::Assigned(claim) if claim.known() => {
                    if let Some(provider) = provider {
                        provider.assign(claim);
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
            failures: Vec::new(),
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
                Ownership::Assigned(claim) if claim.allocated() => Action::Persist(claim),
                Ownership::Assigned(claim) => Action::Confirm(claim),
            };
            return;
        }
        self.current += 1;
        if self.current == self.providers.len() {
            self.current = 0;
            let ids = self.unclaimed();
            if ids.is_empty() {
                self.next_delete();
            } else {
                self.action = Action::Discover(ids);
            }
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
                    self.providers[self.current].assign(claim);
                    self.next_claim();
                }
                Err(why) => self.pending(format!(
                    "sandbox {} is still pending on {}: {why}",
                    claim.id.as_str(),
                    claim.provider
                )),
            },
            Action::Record(Deletions { ids, deleted, .. }) => {
                self.finish_delete(&ids, deleted, result);
            }
            _ => unreachable!("only a confirmation or receipt can be checked"),
        }
    }

    fn pending(&mut self, error: String) {
        self.unresolved = true;
        self.failures.push(error);
        self.next_claim();
    }

    // A listing can include another provider's only evidence. Resolve all
    // launch operations before treating a listed ID as a separate allocation.
    fn unclaimed(&self) -> BTreeMap<String, BTreeSet<usize>> {
        let mut ids = BTreeMap::<String, BTreeSet<usize>>::new();
        if !self.unresolved {
            for (index, provider) in self.providers.iter().enumerate() {
                for id in provider.listing.iter().flatten() {
                    if !provider.assigned.contains_key(id.as_str()) {
                        ids.entry(id.as_str().to_owned()).or_default().insert(index);
                    }
                }
            }
        }
        ids
    }

    pub(crate) fn discover(
        &mut self,
        mut save: impl FnMut(&Name, &SandboxId) -> Result<String, String>,
    ) {
        let Action::Discover(ids) = mem::replace(&mut self.action, Action::List) else {
            unreachable!("only an unclaimed ID needs a new slot")
        };
        for (id, sources) in ids {
            let id = SandboxId::from(id);
            let shared = sources.len() > 1;
            if shared {
                let names = sources
                    .iter()
                    .map(|&i| self.providers[i].name.as_str())
                    .collect::<Vec<_>>();
                self.failures.push(format!(
                    "sandbox `{}` appeared on providers {}. Check ownership before reaping",
                    id.as_str(),
                    names.join(", ")
                ));
            }
            for index in sources {
                let provider = &mut self.providers[index];
                let name = &provider.name;
                let key = id.as_str();
                match save(name, &id) {
                    Err(why) => self.failures.push(format!(
                        "sandbox `{key}` listed by provider `{name}` remains unconfirmed: {why}"
                    )),
                    Ok(_) if shared => {}
                    Ok(slot) => {
                        let assigned = provider.assigned.entry(key.to_owned()).or_default();
                        assigned.slots.push(slot);
                    }
                }
            }
        }
        self.next_delete();
    }

    fn next_delete(&mut self) {
        while let Some(provider) = self.providers.front_mut() {
            let mut ids = match &mut provider.listing {
                Ok(listed) => mem::take(listed),
                Err(_) => Vec::new(),
            };
            // A legacy removal can refer to an earlier use of the ID. A retry
            // could erase the only evidence of a launch that is still hidden.
            let eligible = |id: &SandboxId| {
                provider
                    .assigned
                    .get(id.as_str())
                    .is_some_and(|a| !self.unresolved || !a.recheck)
            };
            let mut seen = BTreeSet::new();
            ids.retain(|id| eligible(id) && seen.insert(id.as_str().to_owned()));
            // Delete checks ownership independently, even if the provider could not list.
            ids.extend(
                provider
                    .known
                    .drain(..)
                    .filter(|id| eligible(id) && !seen.contains(id.as_str())),
            );
            if !ids.is_empty() {
                self.action = Action::Delete(ids);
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
            self.action = Action::Record(Deletions {
                ids,
                deleted: result,
                assigned: mem::take(&mut self.providers[0].assigned),
            });
        } else {
            self.finish_delete(&ids, result, Ok(()));
        }
    }

    fn finish_delete(
        &mut self,
        ids: &[SandboxId],
        deleted: Result<(), Undeleted>,
        recorded: Result<(), String>,
    ) {
        let deleted = deleted.map_err(|failure| {
            let failed = ids
                .iter()
                .filter(|id| failure.why(id).is_some())
                .map(SandboxId::as_str)
                .collect::<Vec<_>>();
            format!(
                "provider `{}` did not confirm deletion of {}: {failure}",
                self.providers[0].name,
                failed.join(", ")
            )
        });
        self.finish_provider(failed_also(deleted, recorded));
        self.next_delete();
    }

    fn finish_provider(&mut self, result: Result<(), String>) {
        let Some(provider) = self.providers.pop_front() else {
            unreachable!("only a listed provider can finish")
        };
        if let Err(error) = failed_also(provider.listing, result) {
            self.failures.push(error);
        }
    }

    pub(crate) fn finish(&self) -> Result<(), String> {
        assert!(self.providers.is_empty());
        if self.failures.is_empty() {
            Ok(())
        } else {
            Err(self.failures.join("; "))
        }
    }
}
