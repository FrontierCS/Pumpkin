use std::collections::BTreeMap;
use std::time::Duration;

use placement::Placed;
use provider::{Checkpoint, Created, SandboxId, Undeleted};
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
        at: Checkpoint<'_>,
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

    fn assign(&mut self, which: Which, claim: Claim) -> &mut Claim {
        let entry = self.assigned.push_mut(Assignment {
            which,
            claim,
            state: State::Outstanding,
        });
        &mut entry.claim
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

pub(crate) struct Start {
    pub which: Which,
    began: Duration,
    pub by: Duration,
    pub claim: Option<Claim>,
    recorded: Result<(), String>,
}

impl Start {
    pub(crate) fn new(which: Which, began: Duration, by: Duration) -> Self {
        Self {
            which,
            began,
            by,
            claim: None,
            recorded: Ok(()),
        }
    }

    pub(crate) fn checkpoint(
        &mut self,
        at: Checkpoint<'_>,
        write: impl FnOnce(Which, &mut Option<Claim>, Checkpoint<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        if matches!(at, Checkpoint::Allocated(_)) {
            if self.claim.is_some() {
                return Err("duplicate provider creation claim".into());
            }
            // After dispatch an error must not skip the provider's shutdown timer.
            self.recorded = write(self.which, &mut self.claim, at);
            return Ok(());
        }
        write(self.which, &mut self.claim, at)
    }

    pub(crate) fn recorded(&self) -> bool {
        self.recorded.is_ok()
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
        start: Start,
        at: Duration,
        result: Result<(Created, T), String>,
    ) -> Result<Creation<T>, String> {
        let name = start.which.name();
        // Keep the claim for the sweep even if completion or its receipt fails.
        let claim = start.claim.map(|claim| {
            self.inventory.issued.remove(&name);
            self.inventory.assign(start.which, claim)
        });
        let retry = start.recorded.is_err();
        let (claim, phases, connection) = match (claim, crate::failed_also(result, start.recorded))
        {
            (Some(claim), Ok((Created { id, phases }, connection))) if id == claim.id => {
                (claim, phases, Ok(connection))
            }
            (_, Ok(_)) => return Err("provider returned an unclaimed sandbox".into()),
            (Some(claim), Err(reason)) if claim.allocated() => (claim, Vec::new(), Err(reason)),
            (claim, Err(reason)) => {
                let pending = claim.is_some() || self.inventory.issued.contains_key(&name);
                return Ok(Creation::Failed(if pending {
                    StartFailure::Pending(reason)
                } else {
                    StartFailure::Released(reason)
                }));
            }
        };
        self.logged.push(log::Entry::Created {
            sandbox: name,
            began: start.began,
            phases,
            at,
        });
        if claim.operation().is_some() || retry {
            self.journal
                .persist(claim)
                .map_err(|why| match &connection {
                    Err(reason) => format!("{reason}; {why}"),
                    Ok(_) => why,
                })?;
        }
        claim.mark_known();
        Ok(Creation::Assigned {
            id: claim.id.clone(),
            connection,
        })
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
        let inventory = &mut *self.inventory;
        let located = inventory
            .issued
            .extract_if(.., |_, (_, launch)| {
                Some(launch.slot.as_str()) == claim.pending_slot()
            })
            .next();
        let assigned = if let Some((_, (which, _))) = located {
            inventory.assign(which, claim.clone())
        } else {
            let pending = inventory
                .assignment(&claim.provider, &claim.id)
                .ok_or("missing claim for a persisted sandbox")?;
            &mut pending.claim
        };
        assigned.mark_known();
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

pub(crate) enum StartFailure {
    Released(String),
    Pending(String),
}

pub(crate) enum Creation<T> {
    Failed(StartFailure),
    Assigned {
        id: SandboxId,
        connection: Result<T, String>,
    },
}
