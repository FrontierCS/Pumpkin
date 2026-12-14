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
    assigned: Vec<(Which, Claim)>,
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

    pub(crate) fn outstanding(&self) -> impl Iterator<Item = Ownership> {
        self.assigned
            .iter()
            .map(|(_, claim)| Ownership::Assigned(claim.clone()))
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
        if let Some(claim) = claim {
            self.inventory.issued.remove(&which.name());
            let claim = if matches!(&result, Ok(Creation::Assigned { .. })) {
                Claim::known(on, &claim.id)
            } else {
                claim
            };
            self.inventory.assigned.push((which, claim));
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
        if let Some((_, (which, _))) = inventory
            .issued
            .extract_if(.., |_, (_, launch)| {
                Some(launch.slot.as_str()) == claim.pending_slot()
            })
            .next()
        {
            inventory.assigned.push((which, known));
        } else {
            let Some((_, pending)) = inventory
                .assigned
                .iter_mut()
                .find(|(_, pending)| pending.provider == claim.provider && pending.id == claim.id)
            else {
                return Err("missing claim for a persisted sandbox".into());
            };
            *pending = known;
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
        let assigned = &mut self.inventory.assigned;
        for id in ids {
            let index = assigned
                .iter()
                .position(|(_, claim)| claim.provider == *name && &claim.id == id);
            let removed = deleted
                .as_ref()
                .err()
                .and_then(|failure| failure.why(id))
                .is_none();
            if removed {
                self.logged.push(log::Entry::Deleted(Deleted {
                    sandbox: index.map(|i| assigned[i].0.name()),
                    provider: name.clone(),
                    id: id.clone(),
                }));
            }
            if let Some(i) = index {
                let slot = assigned[i].0.record_dir(self.placed.workflow());
                if removed {
                    assigned.remove(i);
                }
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
