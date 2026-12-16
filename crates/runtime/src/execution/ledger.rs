//! A slot has at most one write in flight. Keep the inventory with
//! the driver so unrelated receipts cannot delay an already known ID.
use std::ops::ControlFlow;
use std::path::Path;

use super::cleanup::Cleanup;
use crate::Entry;
use crate::record::claim::{Claim, Journal, Launch, Storage};
use crate::record::replace::{Publication, Step};
use crate::sandbox::{Inventory, LiveReceipts, Removal, Saved, Update};

pub(super) enum Request {
    Publish(Publication),
    Issue(u64, Launch),
    Command(u64, Update),
    Socket(u64, Update),
    Persist(u64, Claim),
    Deleted(u64, Removal),
    Receipt(Box<Cleanup>, Inventory),
}

pub(super) enum Reply {
    Published(Result<(), String>),
    Issued(u64, Result<Launch, String>),
    Command(u64, Saved),
    Socket(u64, Saved),
    Persisted(u64, Claim, Result<(), String>),
    Deleted(u64, Result<(), String>),
    Sweep(Box<Cleanup>, Inventory),
}

impl Request {
    pub(super) fn write(
        self,
        journal: &mut Journal<impl Storage>,
        logged: &mut Vec<Entry>,
        dir: &Path,
        apply: impl FnMut(Step<'_>) -> Result<(), String>,
    ) -> ControlFlow<Reply, Publication> {
        ControlFlow::Break(match self {
            Self::Publish(publication) => match publication.advance(dir, apply) {
                Ok(Some(next)) => return ControlFlow::Continue(next),
                result => Reply::Published(result.map(drop)),
            },
            Self::Issue(id, launch) => Reply::Issued(id, journal.issue(&launch).map(|()| launch)),
            Self::Command(id, update) => Reply::Command(id, update.save(journal)),
            Self::Socket(id, update) => Reply::Socket(id, update.save(journal)),
            Self::Persist(id, claim) => {
                let result = journal.persist(&claim);
                Reply::Persisted(id, claim, result)
            }
            Self::Deleted(id, removals) => Reply::Deleted(id, removals.save(journal)),
            Self::Receipt(mut cleanup, mut inventory) => {
                cleanup.record(&mut LiveReceipts {
                    inventory: &mut inventory,
                    journal,
                    logged,
                });
                Reply::Sweep(cleanup, inventory)
            }
        })
    }
}

impl Reply {
    pub(super) fn apply(&mut self, inventory: &mut Inventory) {
        match self {
            Self::Command(_, saved) | Self::Socket(_, saved) => inventory.checked(saved),
            Self::Sweep(_, state) => *inventory = std::mem::take(state),
            Self::Issued(..) | Self::Persisted(..) | Self::Deleted(..) | Self::Published(_) => {}
        }
    }
}
