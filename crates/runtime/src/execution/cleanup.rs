//! Drive the same release as reap, yielding on every external operation.
use std::collections::BTreeMap;

use placement::Placed;
use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use schema::workflow::RoleId;

use crate::record::claim::{Claim, Ownership};
use crate::sandbox::sweep::{Action, Release};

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
    fn record(
        &mut self,
        on: &Name,
        ids: &[SandboxId],
        result: &Result<(), Undeleted>,
    ) -> Result<(), String>;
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

    pub(super) fn complete(&mut self, reply: Reply) {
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

    pub(super) fn advance<R: Receipts>(
        &mut self,
        receipts: &mut R,
        mut issue: impl FnMut(&R, RoleId, Request<'_>) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        while let Some(step) = self.release.step() {
            let role = step.provider;
            let result = match step.action {
                Action::List => {
                    issue(receipts, role, Request::List).map_err(|e| Reply::Listed(Err(e)))
                }
                Action::Locate(launch) => issue(receipts, role, Request::Locate(&launch.name))
                    .map_err(|e| Reply::Located(Err(e))),
                Action::Confirm(claim) => issue(receipts, role, Request::Confirm(claim))
                    .map_err(|e| Reply::Checked(Err(e))),
                Action::Delete(ids) => issue(receipts, role, Request::Delete(&ids[self.removed]))
                    .map_err(|e| Reply::Deleted(Err(e))),
                Action::Persist(claim) => {
                    let result = receipts.persist(claim);
                    self.release.checked(result);
                    continue;
                }
                Action::Record { ids, deleted } => {
                    let result = receipts.record(step.name, ids, deleted);
                    self.release.checked(result);
                    continue;
                }
            };
            match result {
                Ok(()) => return None,
                Err(reply) => self.complete(reply),
            }
        }
        Some(self.release.finish().result())
    }
}
