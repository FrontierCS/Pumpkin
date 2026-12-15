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
    issued: BTreeMap<Name, Issued>,
    deletions: u64,
    assigned: BTreeMap<Name, BTreeMap<String, Vec<Assignment>>>,
}

struct Issued {
    which: Which,
    launch: Intent,
    after: u64,
}

// A later list can return a deleted ID. Keep its slot until a new launch reuses the ID.
struct Assignment {
    which: Which,
    claim: Claim,
    state: State,
}

enum State {
    Outstanding,
    Deleted(u64),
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
        entry.insert(Issued {
            which,
            launch,
            after: self.deletions,
        });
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
            let written = write(&slot, next, previous);
            match next {
                Some(claim) if claim.allocated() => {
                    let assignments = self.assign(which, claim.clone());
                    crate::failed_also(written, check_overlap(assignments))
                }
                None => {
                    self.issued.remove(&which.name());
                    written
                }
                Some(_) => written,
            }
        })
    }

    fn assign(&mut self, which: Which, claim: Claim) -> &mut [Assignment] {
        let after = self
            .issued
            .remove(&which.name())
            .map_or(self.deletions, |issued| issued.after);
        let assignments = self
            .assigned
            .entry(claim.provider.clone())
            .or_default()
            .entry(claim.id.as_str().to_owned())
            .or_default();
        // Compare with dispatch, not the reply. A delayed claim or lookup
        // can arrive after a conflicting launch has already been deleted.
        assignments.retain(|entry| !matches!(entry.state, State::Deleted(at) if at <= after));
        // Even a conflicting launch needs a fresh deletion receipt.
        assignments.push(Assignment {
            which,
            claim,
            state: State::Outstanding,
        });
        assignments
    }

    fn assignments(&mut self, provider: &Name, id: &SandboxId) -> &mut [Assignment] {
        self.assigned
            .get_mut(provider)
            .and_then(|ids| ids.get_mut(id.as_str()))
            .map_or(&mut [], Vec::as_mut_slice)
    }

    pub(crate) fn outstanding(&self) -> impl Iterator<Item = Ownership> {
        self.assigned
            .values()
            .flat_map(BTreeMap::values)
            .flatten()
            .filter_map(|entry| match entry.state {
                State::Outstanding => Some(Ownership::Assigned(entry.claim.clone())),
                State::Deleted(_) => None,
            })
            .chain(
                self.issued
                    .values()
                    .map(|issued| Ownership::Launch(issued.launch.clone())),
            )
    }
}

fn check_overlap(assignments: &[Assignment]) -> Result<(), String> {
    match assignments {
        [first, second, ..] => Err(format!(
            "provider `{}` assigned sandbox ID `{}` to both {} and {}",
            first.claim.provider,
            first.claim.id.as_str(),
            first.which.name(),
            second.which.name()
        )),
        [] | [_] => Ok(()),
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
        let claim = if let Some(claim) = start.claim {
            let assignments = if claim.allocated() {
                self.inventory.assignments(&claim.provider, &claim.id)
            } else {
                self.inventory.assign(start.which, claim)
            };
            check_overlap(assignments)?;
            let entry = assignments
                .first_mut()
                .ok_or("missing sandbox allocation")?;
            Some(&mut entry.claim)
        } else {
            None
        };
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
            .values()
            .find(|issued| Some(issued.launch.slot.as_str()) == claim.pending_slot());
        if let Some(issued) = located {
            let mut known = claim.clone();
            known.mark_known();
            // The ID is durable. Report a conflict when recording deletion
            // so this sweep also releases the sandbox it just located.
            inventory.assign(issued.which, known);
        } else {
            let pending = inventory
                .assignments(&claim.provider, &claim.id)
                .iter_mut()
                .find(|entry| entry.claim.pending_slot() == claim.pending_slot())
                .ok_or("missing claim for a persisted sandbox")?;
            pending.claim.mark_known();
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
        self.inventory.deletions += 1;
        let at = self.inventory.deletions;
        for id in ids {
            let entries = self.inventory.assignments(name, id);
            result = crate::failed_also(result, check_overlap(entries));
            // A delete already in flight cannot release a later claim.
            let mut assignments = entries
                .iter_mut()
                .filter(|entry| entry.claim.pending_slot().is_none())
                .peekable();
            let removed = deleted
                .as_ref()
                .err()
                .and_then(|failure| failure.why(id))
                .is_none();
            if removed {
                self.logged.push(log::Entry::Deleted(Deleted {
                    sandbox: assignments.peek().map(|entry| entry.which.name()),
                    provider: name.clone(),
                    id: id.clone(),
                }));
            }
            for entry in assignments {
                let slot = entry.which.record_dir(self.placed.workflow());
                entry.state = if removed {
                    State::Deleted(at)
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
