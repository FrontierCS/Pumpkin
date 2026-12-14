//! A runner operation resumes its holder only after the owner records the
//! numbered command, transfer or change of lease state that completed it.

use std::collections::BTreeMap;

use decision::{Core, Event, JobId, LeaseId};
use schema::sandbox::op::{Last, LeaseState, LeaseStatusReply, OpReply};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Open,
    Run,
    Copy,
    Close,
}

pub(super) struct Waiter {
    job: JobId,
    operation: Operation,
    number: Option<u64>,
}

pub(super) type Receipt = (JobId, Result<LeaseStatusReply, String>);

pub(super) fn watch(
    waiters: &mut BTreeMap<LeaseId, Waiter>,
    core: &mut Core<'_>,
    job: JobId,
    operation: Operation,
    reply: OpReply,
) -> Result<Option<Result<LeaseStatusReply, String>>, String> {
    let id = match reply {
        OpReply::Refused { message, .. } => {
            return Ok(Some(Err(message)));
        }
        OpReply::Lease(accepted) => LeaseId(accepted.lease),
        OpReply::Ops(_) | OpReply::Call(_) | OpReply::Status(_) | OpReply::LeaseStatus(_) => {
            return Err(
                "the core replied to a body session operation with another kind of reply"
                    .to_owned(),
            );
        }
    };
    let status = core
        .take_receipt(job, id)
        .ok_or_else(|| format!("the accepted lease {} has no such holder", id.0))?;
    let number = match &status.last {
        Some(Last::Command(last)) => Some(last.command),
        Some(Last::Transfer(last)) => Some(last.transfer),
        None => None,
    };
    let waiter = Waiter {
        job,
        operation,
        number,
    };
    if let Some(result) = waiter.completed(status) {
        return Ok(Some(result));
    }
    waiters.insert(id, waiter);
    Ok(None)
}

pub(super) fn receipt(
    waiters: &mut BTreeMap<LeaseId, Waiter>,
    core: &mut Core<'_>,
    event: &Event,
) -> Option<Receipt> {
    let lease = match event {
        Event::LeaseReady { lease }
        | Event::LeaseEnded { lease }
        | Event::LeaseFailed { lease, .. }
        | Event::CommandEnded { lease, .. }
        | Event::TransferEnded { lease, .. } => *lease,
        _ => return None,
    };
    let waiter = waiters.get(&lease)?;
    let job = waiter.job;
    let result = match event {
        Event::LeaseFailed { reason, .. } => Some(Err(reason.clone())),
        _ => core
            .take_receipt(job, lease)
            .and_then(|status| waiter.completed(status)),
    };
    let receipt = result?;
    waiters.remove(&lease);
    Some((job, receipt))
}

impl Waiter {
    fn completed(&self, status: LeaseStatusReply) -> Option<Result<LeaseStatusReply, String>> {
        let ready = match self.operation {
            Operation::Open => status.state == LeaseState::Ready,
            Operation::Run | Operation::Copy => {
                status.state == LeaseState::Ready
                    && match &status.last {
                        Some(Last::Command(last)) => {
                            Some(last.command) == self.number && last.end.is_some()
                        }
                        Some(Last::Transfer(last)) => {
                            Some(last.transfer) == self.number && last.end.is_some()
                        }
                        None => false,
                    }
            }
            Operation::Close => status.state == LeaseState::Closed,
        };
        if ready {
            Some(Ok(status))
        } else if matches!(
            status.state,
            LeaseState::Closed | LeaseState::Expired | LeaseState::Failed
        ) {
            Some(Err(status.failure.unwrap_or_else(|| {
                format!("lease {} ended ({:?})", status.lease, status.state)
            })))
        } else {
            None
        }
    }
}
