//! Drive the same release as reap, yielding on every external operation.
use std::collections::BTreeMap;

use placement::Placed;
use provider::{SandboxId, Undeleted};
use schema::ir::Name;
use schema::workflow::RoleId;

use crate::record::claim::{Claim, Ownership};
use crate::sandbox::sweep::{Action, Release, SweepReport};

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
    pending: Vec<Provider>,
    report: SweepReport,
}

struct Provider {
    name: Name,
    role: RoleId,
    release: Release,
    removed: usize,
    failures: Vec<(SandboxId, String)>,
}

impl Cleanup {
    pub(crate) fn new(slot: u64, placed: &Placed, claims: Vec<Ownership>) -> Result<Self, String> {
        let mut by_provider = BTreeMap::new();
        for (role, _) in placed.workflow().roles() {
            let name = &placed.placement(role).provider;
            by_provider
                .entry(name.clone())
                .or_insert((role, Vec::new()));
        }
        for claim in claims {
            let (_, known) = by_provider
                .get_mut(claim.provider())
                .ok_or_else(|| format!("no plan for provider `{}`", claim.provider()))?;
            known.push(claim);
        }
        let pending = by_provider
            .into_iter()
            .rev()
            .map(|(name, (role, claims))| Provider {
                release: Release::new(&name, claims),
                name,
                role,
                removed: 0,
                failures: Vec::new(),
            })
            .collect();
        Ok(Self {
            slot,
            pending,
            report: SweepReport::new(),
        })
    }

    pub(super) fn deleting(&self) -> Option<(&Name, &SandboxId)> {
        let provider = self.pending.last()?;
        let Action::Delete(ids) = provider.release.action() else {
            return None;
        };
        Some((&provider.name, ids.get(provider.removed)?))
    }

    pub(super) fn complete(&mut self, reply: Reply) {
        let Some(provider) = self.pending.last_mut() else {
            unreachable!("a cleanup reply requires a pending provider")
        };
        match reply {
            Reply::Listed(ids) => provider.release.listed(ids),
            Reply::Located(result) => provider.release.located(result),
            Reply::Checked(result) => provider.release.checked(result),
            Reply::Deleted(result) => {
                let Action::Delete(ids) = provider.release.action() else {
                    unreachable!("only deletion returns a sandbox receipt")
                };
                if let Err(why) = result {
                    provider.failures.push((ids[provider.removed].clone(), why));
                }
                provider.removed += 1;
                if provider.removed == ids.len() {
                    provider
                        .release
                        .deleted(Undeleted::of(std::mem::take(&mut provider.failures)));
                }
            }
        }
    }

    pub(super) fn advance<R: Receipts>(
        &mut self,
        receipts: &mut R,
        mut issue: impl FnMut(&R, RoleId, Request<'_>) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        while let Some(provider) = self.pending.last_mut() {
            let role = provider.role;
            let result = match provider.release.action() {
                Action::List => {
                    issue(receipts, role, Request::List).map_err(|e| Reply::Listed(Err(e)))
                }
                Action::Locate(launch) => issue(receipts, role, Request::Locate(&launch.name))
                    .map_err(|e| Reply::Located(Err(e))),
                Action::Confirm(claim) => issue(receipts, role, Request::Confirm(claim))
                    .map_err(|e| Reply::Checked(Err(e))),
                Action::Delete(ids) => {
                    issue(receipts, role, Request::Delete(&ids[provider.removed]))
                        .map_err(|e| Reply::Deleted(Err(e)))
                }
                Action::Persist(claim) => {
                    let result = receipts.persist(claim);
                    provider.release.checked(result);
                    continue;
                }
                Action::Record { ids, deleted } => {
                    let result = receipts.record(&provider.name, ids, deleted);
                    provider.release.checked(result);
                    continue;
                }
                Action::Done => {
                    if let Some(done) = self.pending.pop() {
                        done.release.finish(&mut self.report);
                    }
                    continue;
                }
            };
            match result {
                Ok(()) => return None,
                Err(reply) => self.complete(reply),
            }
        }
        Some(std::mem::replace(&mut self.report.result, Ok(())))
    }
}
