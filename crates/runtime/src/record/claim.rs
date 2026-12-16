//! The provider supplies the evidence needed to rule out a late create.
//! Only the driver decides when that evidence can be discarded.

use ownership::{Deletion, Receipt, Snapshot};
use provider::SandboxId;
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
    pub(crate) slot: String,
    evidence: Evidence,
}

#[derive(Clone)]
enum Evidence {
    Known,
    Recheck,
    Pending(Value),
    Allocated,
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
            slot: self.slot,
            evidence: Evidence::Allocated,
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
        mut snapshot: Snapshot,
        reaped: &[u8],
    ) -> Result<Vec<Self>, String> {
        let legacy = reaps::apply(run, &mut snapshot.slots, reaped)?;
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
                } => (provider, id, Evidence::Pending(operation)),
                Receipt::Created {
                    delete: Some(Deletion::Deleted),
                    ..
                } => continue,
                Receipt::Created { provider, id, .. } => {
                    let evidence = if legacy.get(&provider).is_some_and(|ids| ids.contains(&id)) {
                        Evidence::Recheck
                    } else {
                        Evidence::Known
                    };
                    (provider, id, evidence)
                }
            };
            claims.push(Self::Assigned(Claim {
                provider,
                id: id.into(),
                slot,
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

    pub(crate) fn mark_known(&mut self) {
        self.evidence = Evidence::Known;
    }

    pub(crate) fn allocated(&self) -> bool {
        matches!(self.evidence, Evidence::Allocated)
    }

    pub(crate) fn next(
        provider: &Name,
        slot: &str,
        step: provider::Checkpoint<'_>,
    ) -> Option<Self> {
        match step {
            provider::Checkpoint::Pending(id, operation) => Some(Self {
                provider: provider.clone(),
                id: id.clone(),
                slot: slot.to_owned(),
                evidence: Evidence::Pending(operation),
            }),
            provider::Checkpoint::Allocated(id) => Some(Self {
                provider: provider.clone(),
                id,
                slot: slot.to_owned(),
                evidence: Evidence::Allocated,
            }),
            provider::Checkpoint::Withdrawn => None,
        }
    }

    pub(crate) fn operation(&self) -> Option<&Value> {
        match &self.evidence {
            Evidence::Known | Evidence::Recheck | Evidence::Allocated => None,
            Evidence::Pending(operation) => Some(operation),
        }
    }

    pub(crate) fn known(&self) -> bool {
        matches!(self.evidence, Evidence::Known | Evidence::Recheck)
    }

    pub(crate) fn recheck(&self) -> bool {
        matches!(self.evidence, Evidence::Recheck)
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
        next: Option<Claim>,
        previous: &mut Option<Claim>,
    ) -> Result<(), String> {
        let result = self.append(slot, next.as_ref().map(Claim::receipt));
        // An assigned ID is already live. Only roll back an operation
        // that the caller will suppress on this failure.
        if result.is_err() && !next.as_ref().is_some_and(Claim::allocated) {
            return if next.is_some() {
                failed_also(
                    result,
                    self.append(slot, previous.as_ref().map(Claim::receipt)),
                )
            } else {
                result
            };
        }
        *previous = next;
        result
    }

    pub(crate) fn discover(&mut self, provider: &Name, id: &SandboxId) -> Result<String, String> {
        // A prior removal receipt can name this ID. Never reuse its slot.
        let offset = self
            .writer
            .next_offset()
            .ok_or("ownership journal write failed")?;
        let slot = format!("listed/{offset}");
        self.known(&slot, provider, id, None)?;
        Ok(slot)
    }

    pub(crate) fn persist(&mut self, claim: &Claim) -> Result<(), String> {
        assert!(!claim.known(), "only a new claim needs a receipt");
        self.known(&claim.slot, &claim.provider, &claim.id, None)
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
