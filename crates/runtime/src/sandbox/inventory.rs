use std::collections::BTreeMap;
use std::time::Duration;

use placement::Placed;
use provider::{Created, Phase, SandboxId, Undeleted};
use schema::ir::Name;
use stdx::Context as _;

use super::{Deleted, Which};
use crate::execution::cleanup::Receipts;
use crate::log;
use crate::record::claim::{Claim, Journal, Launch as Intent, Ownership, Storage};

// A live driver knows about proven non-dispatch even if syncing a removal
// fails. A new driver must instead reconstruct ownership from the record.
#[derive(Default)]
pub(crate) struct Inventory {
    issued: BTreeMap<Name, (Which, Intent)>,
    assigned: Vec<Assignment>,
}

// A later list can return a deleted ID. Its next receipt still belongs to the same slot.
struct Assignment {
    which: Which,
    claim: Claim,
    state: State,
}

enum State {
    Outstanding,
    Deleted,
}

impl Inventory {
    pub(crate) fn issue(
        &mut self,
        which: Which,
        placed: &Placed,
        write: impl FnOnce(&Intent) -> Result<(), String>,
    ) -> Result<(), String> {
        let name = which.name();
        let std::collections::btree_map::Entry::Vacant(entry) = self.issued.entry(name.clone())
        else {
            return Err(format!("a launch of {name} is already in progress"));
        };
        let launch = Intent {
            name,
            provider: placed.placement(which.role()).provider.clone(),
            slot: which.record_dir(placed.workflow()),
        };
        write(&launch)?;
        entry.insert((which, launch));
        Ok(())
    }

    pub(crate) fn checkpoint(
        &mut self,
        which: Which,
        placed: &Placed,
        claim: &mut Option<Claim>,
        at: provider::Checkpoint<'_>,
        write: impl FnOnce(&str, Option<&Claim>, Option<&Claim>) -> Result<(), String>,
    ) -> Result<(), String> {
        let provider = &placed.placement(which.role()).provider;
        let slot = which.record_dir(placed.workflow());
        Claim::checkpoint(claim, provider, &slot, at, |next, previous| {
            if next.is_none() {
                self.issued.remove(&which.name());
            }
            write(&slot, next, previous)
        })
    }

    fn assign(&mut self, which: Which, claim: Claim) {
        self.assigned.push(Assignment {
            which,
            claim,
            state: State::Outstanding,
        });
    }

    fn assignment(&mut self, provider: &Name, id: &SandboxId) -> Option<&mut Assignment> {
        self.assigned
            .iter_mut()
            .find(|entry| entry.claim.provider == *provider && entry.claim.id == *id)
    }

    pub(crate) fn outstanding(&self) -> impl Iterator<Item = Ownership> {
        self.assigned
            .iter()
            .filter_map(|entry| match entry.state {
                State::Outstanding => Some(Ownership::Assigned(entry.claim.clone())),
                State::Deleted => None,
            })
            .chain(
                self.issued
                    .values()
                    .map(|(_, launch)| Ownership::Launch(launch.clone())),
            )
    }
}

pub(crate) struct LiveReceipts<'a, S> {
    pub inventory: &'a mut Inventory,
    pub journal: &'a mut Journal<S>,
    pub placed: &'a Placed,
    pub logged: &'a mut Vec<log::Entry>,
}

impl<S: Storage> LiveReceipts<'_, S> {
    pub(crate) fn created<T>(
        &mut self,
        which: Which,
        began: Duration,
        at: Duration,
        claim: Option<Claim>,
        result: Result<(Created, T), String>,
    ) -> Result<Creation<T>, String> {
        let on = &self.placed.placement(which.role()).provider;
        let workflow = self.placed.workflow();
        let report = |phases| {
            self.logged.push(log::Entry::Created {
                sandbox: which.name(),
                began,
                phases,
                at,
            });
        };
        let result = created(claim.as_ref(), result, report, |id| {
            let slot = which.record_dir(workflow);
            self.journal.known(&slot, on, id, None)
        });
        let claimed = claim.is_some();
        if let Some(claim) = claim {
            self.inventory.issued.remove(&which.name());
            let claim = if matches!(&result, Ok(Creation::Assigned { .. })) {
                Claim::known(on, &claim.id)
            } else {
                claim
            };
            self.inventory.assign(which, claim);
        }
        // A failed call or lease releases its instance for reuse. Only a
        // run-wide sweep can resolve a launch without a confirmed ID.
        if let Ok(Creation::Failed(reason)) = &result
            && matches!(which, Which::Call(..) | Which::Lease(..))
            && (claimed || self.inventory.issued.contains_key(&which.name()))
        {
            return Err(format!(
                "the launch of {} is unresolved: {reason}",
                which.name()
            ));
        }
        result
    }

    pub(crate) fn after_delete(
        &mut self,
        which: Which,
        id: &SandboxId,
        deleted: Result<(), Undeleted>,
    ) -> Result<(), String> {
        let recorded = self.record(
            &self.placed.placement(which.role()).provider,
            std::slice::from_ref(id),
            &deleted,
        );
        crate::failed_also(deleted.context("deleting the sandbox failed"), recorded)
    }
}

impl<S: Storage> Receipts for LiveReceipts<'_, S> {
    fn persist(&mut self, claim: &Claim) -> Result<(), String> {
        self.journal.persist(claim)?;
        let known = Claim::known(&claim.provider, &claim.id);
        let inventory = &mut *self.inventory;
        let located = inventory
            .issued
            .extract_if(.., |_, (_, launch)| {
                Some(launch.slot.as_str()) == claim.pending_slot()
            })
            .next();
        if let Some((_, (which, _))) = located {
            inventory.assign(which, known);
        } else {
            let pending = inventory
                .assignment(&claim.provider, &claim.id)
                .ok_or("missing claim for a persisted sandbox")?;
            pending.claim = known;
        }
        Ok(())
    }

    fn record(
        &mut self,
        name: &Name,
        ids: &[SandboxId],
        deleted: &Result<(), Undeleted>,
    ) -> Result<(), String> {
        let mut result = Ok(());
        for id in ids {
            let assignment = self.inventory.assignment(name, id);
            let removed = deleted
                .as_ref()
                .err()
                .and_then(|failure| failure.why(id))
                .is_none();
            if removed {
                self.logged.push(log::Entry::Deleted(Deleted {
                    sandbox: assignment.as_ref().map(|entry| entry.which.name()),
                    provider: name.clone(),
                    id: id.clone(),
                }));
            }
            if let Some(entry) = assignment {
                let slot = entry.which.record_dir(self.placed.workflow());
                entry.state = if removed {
                    State::Deleted
                } else {
                    State::Outstanding
                };
                result =
                    crate::failed_also(result, self.journal.known(&slot, name, id, Some(removed)));
            }
        }
        result
    }
}

pub(crate) enum Creation<T> {
    Failed(String),
    Assigned {
        id: SandboxId,
        connection: Result<T, String>,
    },
}

fn created<T>(
    claim: Option<&Claim>,
    result: Result<(Created, T), String>,
    report: impl FnOnce(Vec<Phase>),
    record: impl FnOnce(&SandboxId) -> Result<(), String>,
) -> Result<Creation<T>, String> {
    match result {
        Ok((Created { id, phases }, connection)) => {
            let Some(claim) = claim.filter(|claim| claim.id == id) else {
                return Err("provider returned an unclaimed sandbox".into());
            };
            report(phases);
            if !claim.confirmed() {
                record(&id)?;
            }
            Ok(Creation::Assigned {
                id,
                connection: Ok(connection),
            })
        }
        Err(reason) => {
            if claim.is_some_and(Claim::allocated) {
                report(Vec::new());
            }
            let Some(claim) = claim.filter(|claim| claim.confirmed()) else {
                return Ok(Creation::Failed(reason));
            };
            // Retry a failed ID write before removing the provider's last link to it.
            record(&claim.id).map_err(|why| format!("{reason}; {why}"))?;
            Ok(Creation::Assigned {
                id: claim.id.clone(),
                connection: Err(reason),
            })
        }
    }
}
