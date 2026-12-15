//! A slot has at most one write in flight. Keep the inventory with
//! the driver so unrelated receipts cannot delay an already known ID.
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Duration;

use placement::Placed;
use provider::Created;

use super::cleanup::Cleanup;
use super::provision::Live;
use crate::Entry;
use crate::record::claim::{Claim, Journal, Launch, Storage};
use crate::record::replace::{Publication, Step};
use crate::sandbox::{Creation, Inventory, LiveReceipts, Removals, Saved, Start, Update};

pub(super) enum Request {
    Publish(Publication),
    Issue(u64, Launch),
    Command(u64, Update),
    Socket(u64, Update),
    Persist(u64, Claim),
    Deleted(u64, Removals),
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
        placed: &Placed,
        logged: &mut Vec<Entry>,
        dir: &Path,
        apply: impl FnMut(Step<'_>) -> Result<(), String>,
    ) -> ControlFlow<Reply, Publication> {
        ControlFlow::Break(match self {
            Self::Publish(publication) => match publication.advance(dir, apply) {
                Ok(Some(next)) => return ControlFlow::Continue(next),
                result => Reply::Published(result.map(drop)),
            },
            Self::Issue(handle, launch) => {
                Reply::Issued(handle, journal.issue(&launch).map(|()| launch))
            }
            Self::Command(handle, update) => Reply::Command(handle, update.save(journal)),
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
                    placed,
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

pub(super) enum Next<C> {
    Persist(Request),
    Registered(Registration<C>),
}

pub(super) struct Assigned<C> {
    pub live: Live,
    pub by: Duration,
    pub allocated: bool,
    pub connection: Result<C, String>,
}

pub(super) type Registration<C> = Result<Assigned<C>, crate::sandbox::StartFailure>;

pub(super) struct Admissions<C> {
    pub inventory: Inventory,
    waiting: BTreeMap<u64, Assigned<C>>,
}

impl<C> Default for Admissions<C> {
    fn default() -> Self {
        Self {
            inventory: Inventory::default(),
            waiting: BTreeMap::new(),
        }
    }
}

impl<C> Admissions<C> {
    pub(super) fn cancel(&mut self, id: u64) {
        if let Some(admission) = self.waiting.get_mut(&id) {
            admission.cancel();
        }
    }

    pub(super) fn begin(
        &mut self,
        id: u64,
        start: Start,
        at: Duration,
        cancelled: bool,
        result: Result<(Created, C), String>,
        logged: &mut Vec<Entry>,
    ) -> Result<Next<C>, String> {
        let which = start.which;
        let by = start.by;
        let allocated = start.claim.as_ref().is_some_and(Claim::allocated);
        let assigned = |sandbox, connection| {
            let mut state = Assigned {
                live: Live { which, sandbox },
                by,
                allocated,
                connection,
            };
            if cancelled {
                state.cancel();
            }
            state
        };
        Ok(match self.inventory.created(start, at, result, logged)? {
            Creation::Failed(why) => Next::Registered(Err(why)),
            Creation::Assigned { id, connection } => Next::Registered(Ok(assigned(id, connection))),
            Creation::Persist { claim, connection } => {
                super::register(
                    &mut self.waiting,
                    id,
                    assigned(claim.id.clone(), connection),
                );
                Next::Persist(Request::Persist(id, claim))
            }
        })
    }

    pub(super) fn persisted(
        &mut self,
        id: u64,
        claim: &Claim,
        result: Result<(), String>,
    ) -> Result<Assigned<C>, String> {
        let admission = self
            .waiting
            .remove(&id)
            .ok_or("missing sandbox admission")?;
        result.map_err(|why| match &admission.connection {
            Err(reason) => format!("{reason}; {why}"),
            Ok(_) => why,
        })?;
        self.inventory.persisted(claim)?;
        Ok(admission)
    }
}

impl<C> Assigned<C> {
    fn cancel(&mut self) {
        if self.connection.is_ok() {
            self.connection = Err("the sandbox was stopped during creation".into());
        }
    }
}
