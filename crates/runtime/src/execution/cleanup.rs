//! Drive the same release as reap, yielding on every external operation.
use std::collections::BTreeMap;
use std::ops::ControlFlow;

use placement::Placed;
use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use schema::workflow::RoleId;

use crate::record::claim::{Claim, Ownership};
use crate::sandbox::Inventory;
use crate::sandbox::sweep::{Action, Deletions, Release};

#[derive(Clone, Copy)]
pub(super) enum Request<'a> {
    List,
    Locate(&'a Name),
    Confirm(&'a Claim),
    Delete(&'a SandboxId),
}

pub(super) enum Reply {
    Listed(Result<Vec<SandboxId>, String>),
    Located(Result<SandboxId, String>),
    Checked(Result<(), String>),
    Deleted(Result<(), String>),
}

pub(crate) trait Receipts {
    fn persist(&mut self, claim: &Claim) -> Result<(), String>;
    fn discover(&mut self, provider: &Name, id: &SandboxId) -> Result<String, String>;
    fn record(&mut self, on: &Name, batch: &Deletions) -> Result<(), String>;
}

pub(crate) struct Cleanup {
    pub slot: u64,
    release: Release<RoleId>,
    removed: usize,
    failures: Vec<(SandboxId, String)>,
}

impl Cleanup {
    pub(crate) fn new(slot: u64, placed: &Placed, claims: Vec<Ownership>) -> Result<Self, String> {
        let mut by_provider = BTreeMap::new();
        for (role, _) in placed.workflow().roles() {
            let name = &placed.placement(role).provider;
            by_provider.entry(name).or_insert(role);
        }
        for claim in &claims {
            if !by_provider.contains_key(claim.provider()) {
                return Err(format!("no plan for provider `{}`", claim.provider()));
            }
        }
        Ok(Self {
            slot,
            release: Release::new(by_provider, claims),
            removed: 0,
            failures: Vec::new(),
        })
    }

    pub(super) fn deleting(&self) -> Option<(&Name, &SandboxId)> {
        let step = self.release.step()?;
        let Action::Delete(ids) = step.action else {
            return None;
        };
        Some((step.name, ids.get(self.removed)?))
    }

    pub(super) fn complete(&mut self, mut reply: Reply, inventory: &Inventory) {
        if let Reply::Listed(Ok(ids)) = &mut reply
            && let Some(step) = self.release.step()
        {
            ids.retain(|id| !inventory.tracked(step.name, id));
        }
        self.resume(reply);
    }

    fn resume(&mut self, reply: Reply) {
        match reply {
            Reply::Listed(ids) => self.release.listed(ids),
            Reply::Located(result) => self.release.located(result),
            Reply::Checked(result) => self.release.checked(result),
            Reply::Deleted(result) => {
                let Some(Action::Delete(ids)) = self.release.step().map(|step| step.action) else {
                    unreachable!("only deletion returns a sandbox receipt")
                };
                if let Err(why) = result {
                    self.failures.push((ids[self.removed].clone(), why));
                }
                self.removed += 1;
                if self.removed == ids.len() {
                    self.removed = 0;
                    self.release
                        .deleted(Undeleted::of(std::mem::take(&mut self.failures)));
                }
            }
        }
    }

    pub(super) fn record(&mut self, receipts: &mut impl Receipts) {
        let Some(step) = self.release.step() else {
            unreachable!("no receipt after sweep")
        };
        let result = match step.action {
            Action::Persist(claim) => receipts.persist(claim),
            Action::Discover(_) => {
                return self
                    .release
                    .discover(|name, id| receipts.discover(name, id));
            }
            Action::Record(batch) => receipts.record(step.name, batch),
            _ => unreachable!("only a persist or deletion requires a receipt"),
        };
        self.release.checked(result);
    }

    pub(super) fn advance(
        &mut self,
        mut issue: impl FnMut(RoleId, Request<'_>) -> Result<(), String>,
    ) -> Progress {
        while let Some(step) = self.release.step() {
            let role = step.provider;
            let result = match step.action {
                Action::List => issue(role, Request::List).map_err(|e| Reply::Listed(Err(e))),
                Action::Locate(launch) => {
                    issue(role, Request::Locate(&launch.name)).map_err(|e| Reply::Located(Err(e)))
                }
                Action::Confirm(claim) => {
                    issue(role, Request::Confirm(claim)).map_err(|e| Reply::Checked(Err(e)))
                }
                Action::Delete(ids) => issue(role, Request::Delete(&ids[self.removed]))
                    .map_err(|e| Reply::Deleted(Err(e))),
                Action::Persist(_) | Action::Discover(_) | Action::Record(_) => {
                    return Progress::Record;
                }
            };
            match result {
                Ok(()) => return Progress::Waiting,
                Err(reply) => self.resume(reply),
            }
        }
        Progress::Done(self.release.finish())
    }
}

pub(super) enum Progress {
    Waiting,
    Record,
    Done(Result<(), String>),
}

pub(super) enum Sweep {
    Drain(Result<(), String>),
    Verify {
        drained: Result<(), String>,
        cleanup: Result<(), String>,
    },
}

impl Sweep {
    pub(super) fn advance(
        self,
        io: &mut dyn super::Shutdown,
    ) -> ControlFlow<Result<(), String>, Self> {
        let (drained, cleanup) = match self {
            Self::Drain(result) => {
                let drained = match io.drain_providers(result) {
                    ControlFlow::Continue(result) => {
                        return ControlFlow::Continue(Self::Drain(result));
                    }
                    ControlFlow::Break(done) => done,
                };
                let cleanup = match io.start_sweep() {
                    Ok(Some(done)) => done,
                    Ok(None) => {
                        return ControlFlow::Continue(Self::Verify {
                            drained,
                            cleanup: Ok(()),
                        });
                    }
                    Err(why) => Err(why),
                };
                (drained, cleanup)
            }
            Self::Verify { drained, cleanup } => match io.drain_providers(cleanup) {
                ControlFlow::Continue(cleanup) => {
                    return ControlFlow::Continue(Self::Verify { drained, cleanup });
                }
                ControlFlow::Break(done) => (drained, done),
            },
        };
        ControlFlow::Break(crate::failed_also(drained, io.finish_sweep(cleanup)))
    }
}
