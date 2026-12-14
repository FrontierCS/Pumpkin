//! The provider supplies the evidence needed to rule out a late create.
//! Only the driver decides when that evidence can be discarded.

use ownership::{Deletion, Receipt, Snapshot};
use provider::SandboxId;
use provider::command::Allocation;
use schema::ir::Name;
use serde_json::Value;
use stdx::Context as _;

use super::reaps;
use crate::failed_also;

#[cfg(all(target_os = "linux", feature = "live"))]
mod disk;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use disk::{Disk, follow, recover, snapshot};

#[derive(Clone)]
pub(crate) struct Claim {
    pub(crate) provider: Name,
    pub(crate) id: SandboxId,
    evidence: Evidence,
}

#[derive(Clone)]
enum Evidence {
    Known,
    Reopened(String),
    Pending {
        operation: Value,
        slot: String,
    },
    Allocated {
        operation: Option<Value>,
        slot: String,
    },
}

#[derive(Clone)]
pub(crate) struct Launch {
    pub provider: Name,
    pub name: Name,
    pub slot: String,
}

impl Launch {
    pub(crate) fn located(self, id: SandboxId) -> Claim {
        Claim {
            provider: self.provider,
            id,
            evidence: Evidence::Allocated {
                operation: None,
                slot: self.slot,
            },
        }
    }
}

#[derive(Clone)]
pub(crate) enum Ownership {
    Launch(Launch),
    Assigned(Claim),
}

impl Ownership {
    pub(crate) fn provider(&self) -> &Name {
        match self {
            Self::Launch(launch) => &launch.provider,
            Self::Assigned(claim) => &claim.provider,
        }
    }

    pub(crate) fn outstanding(
        run: &str,
        snapshot: Snapshot,
        reaped: &[u8],
    ) -> Result<Vec<Self>, String> {
        let removed = reaps::removed(run, reaped).context(reaps::REAPS)?;
        let mut claims = Vec::new();
        for (slot, record) in snapshot.slots {
            let (provider, id, evidence) = match record {
                Receipt::Launch { provider, launch } => {
                    claims.push(Self::Launch(Launch {
                        provider,
                        name: launch,
                        slot,
                    }));
                    continue;
                }
                Receipt::Pending {
                    provider,
                    id,
                    operation,
                } => (provider, id, Evidence::Pending { operation, slot }),
                Receipt::Created {
                    delete: Some(Deletion::Deleted),
                    ..
                } => continue,
                Receipt::Created { provider, id, .. } => {
                    if removed.get(&provider).is_some_and(|ids| ids.contains(&id)) {
                        continue;
                    }
                    (provider, id, Evidence::Reopened(slot))
                }
            };
            claims.push(Self::Assigned(Claim {
                provider,
                id: id.into(),
                evidence,
            }));
        }
        Ok(claims)
    }
}

impl Claim {
    fn receipt(&self) -> Receipt {
        let provider = self.provider.clone();
        let id = self.id.as_str().to_owned();
        match self.operation() {
            Some(operation) => Receipt::Pending {
                provider,
                id,
                operation: operation.clone(),
            },
            None => Receipt::Created {
                provider,
                id,
                delete: None,
            },
        }
    }

    pub(crate) fn known(provider: &Name, id: &SandboxId) -> Self {
        Self {
            provider: provider.clone(),
            id: id.clone(),
            evidence: Evidence::Known,
        }
    }

    pub(crate) fn allocated(&self) -> bool {
        matches!(self.evidence, Evidence::Allocated { .. })
    }

    pub(crate) fn checkpoint(
        current: &mut Option<Self>,
        provider: &Name,
        slot: &str,
        step: provider::Checkpoint<'_>,
        write: impl FnOnce(Option<&Self>, Option<&Self>) -> Result<(), String>,
    ) -> Result<(), String> {
        let next = match step {
            provider::Checkpoint::Pending(id, operation) => Some(Self {
                provider: provider.clone(),
                id: id.clone(),
                evidence: Evidence::Pending {
                    operation,
                    slot: slot.to_owned(),
                },
            }),
            provider::Checkpoint::Allocated(allocation) => {
                let (id, operation) = match allocation {
                    Allocation::Known(id) => (id, None),
                    Allocation::Pending(id, token) => (id, Some(token)),
                };
                Some(Self {
                    provider: provider.clone(),
                    id,
                    evidence: Evidence::Allocated {
                        operation,
                        slot: slot.to_owned(),
                    },
                })
            }
            provider::Checkpoint::Withdrawn => None,
        };
        if next.as_ref().is_some_and(Self::allocated) {
            // The provider has already assigned this ID. A failed write must
            // leave it in the driver's inventory for cleanup.
            *current = next;
            return write(current.as_ref(), None);
        }
        write(next.as_ref(), current.as_ref())?;
        *current = next;
        Ok(())
    }

    pub(crate) fn confirmed(&self) -> bool {
        self.operation().is_none()
    }

    pub(crate) fn operation(&self) -> Option<&Value> {
        match &self.evidence {
            Evidence::Known | Evidence::Reopened(_) => None,
            Evidence::Pending { operation, .. } => Some(operation),
            Evidence::Allocated { operation, .. } => operation.as_ref(),
        }
    }

    pub(crate) fn slot(&self) -> Option<&str> {
        match &self.evidence {
            Evidence::Pending { slot, .. }
            | Evidence::Allocated { slot, .. }
            | Evidence::Reopened(slot) => Some(slot),
            Evidence::Known => None,
        }
    }

    pub(crate) fn needs_receipt(&self) -> bool {
        matches!(
            self.evidence,
            Evidence::Allocated { .. } | Evidence::Pending { .. }
        )
    }
}

pub(crate) trait Storage {
    fn stage(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()>;
    fn write(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()>;
    fn sync(&mut self) -> std::io::Result<()>;
}

pub(crate) struct Journal<S> {
    pub(crate) storage: S,
    pub(crate) writer: ownership::Writer,
}

impl<S: Storage> Journal<S> {
    fn append(&mut self, slot: &str, receipt: Option<Receipt>) -> Result<(), String> {
        let mut first = Ok(());
        self.writer
            .append(slot, receipt, |offset, bytes| {
                self.storage.stage(offset, bytes)?;
                let mut put = || {
                    self.storage.write(offset, bytes)?;
                    self.storage.sync()
                };
                first = put();
                // A failed sync may have lost the frame. Repair the same position
                // before allowing a rollback or any subsequent launch.
                if first.is_err() {
                    put()?;
                }
                Ok(())
            })
            .context("writing sandbox ownership")?;
        first.context("persisting sandbox ownership")
    }

    pub(crate) fn issue(&mut self, launch: &Launch) -> Result<(), String> {
        let receipt = Receipt::Launch {
            provider: launch.provider.clone(),
            launch: launch.name.clone(),
        };
        match self.append(&launch.slot, Some(receipt)) {
            Ok(()) => Ok(()),
            Err(why) => failed_also(Err(why), self.append(&launch.slot, None)),
        }
    }

    pub(crate) fn checkpoint(
        &mut self,
        slot: &str,
        next: Option<&Claim>,
        previous: Option<&Claim>,
    ) -> Result<(), String> {
        let Some(next) = next else {
            return self.append(slot, None);
        };
        let result = self.append(slot, Some(next.receipt()));
        // An assigned ID is already live. Only roll back an operation
        // that the caller will suppress on this failure.
        if result.is_err() && !next.allocated() {
            return failed_also(result, self.append(slot, previous.map(Claim::receipt)));
        }
        result
    }

    pub(crate) fn persist(&mut self, claim: &Claim) -> Result<(), String> {
        match &claim.evidence {
            Evidence::Known | Evidence::Reopened(_) => {
                unreachable!("only a new claim needs a receipt")
            }
            Evidence::Pending { slot, .. } | Evidence::Allocated { slot, .. } => {
                self.known(slot, &claim.provider, &claim.id, None)
            }
        }
    }

    pub(crate) fn known(
        &mut self,
        slot: &str,
        on: &Name,
        id: &SandboxId,
        deleted: Option<bool>,
    ) -> Result<(), String> {
        self.append(
            slot,
            Some(Receipt::Created {
                provider: on.clone(),
                id: id.as_str().to_owned(),
                delete: deleted.map(|ok| {
                    if ok {
                        Deletion::Deleted
                    } else {
                        Deletion::Failed
                    }
                }),
            }),
        )
    }
}
