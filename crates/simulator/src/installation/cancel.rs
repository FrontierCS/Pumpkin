use controller_link::cancel::{self, Answer, RunReaped};
use controller_link::retry::Attempt;
use controller_link::stream::{self, Unanswered};

use super::{Batch, Disruption, Spec, builder, copy};

pub(super) struct Stopping(Vec<u8>);

impl Stopping {
    pub(super) fn sent() -> Self {
        let mut bytes = Vec::new();
        cancel::stopping(&mut bytes).unwrap();
        Self(bytes)
    }
}

pub(super) fn finish(
    spec: &Spec,
    stopping: Option<Stopping>,
    clients: &mut copy::Clients,
    batch: &mut Batch,
) {
    let id = spec.run.as_str();
    let running = !matches!(spec.fault, Disruption::Build(builder::Failure::Cancel));
    assert_eq!(stopping.is_some(), running);
    let mut wire = stopping.map_or_else(Vec::new, |sent| sent.0);
    let notice = wire.len();
    let answer = if running {
        Answer::Ended {
            reaped: RunReaped {
                id: id.to_owned(),
                record: format!("runs/{id}"),
                unreached: Vec::new(),
                sandboxes: Vec::new(),
                sockets: None,
                lost: false,
                failed: None,
            },
        }
    } else {
        Answer::Unstarted
    };
    cancel::write(&mut wire, Ok(answer)).unwrap();
    let end = match spec.seed % 3 {
        0 => 0,
        1 => wire.len() - 1,
        _ => wire.len(),
    };
    let mut notices = 0;
    let mut uncertain = false;
    let received = stream::once(
        || match cancel::read(&mut &wire[..end], || notices += 1) {
            Ok(result) => Ok(Attempt::Done(result)),
            Err(Unanswered::Unreached(reason)) => Ok(Attempt::Cut { reason, at: end }),
            Err(Unanswered::Failed(error)) => Err(error),
        },
        |reason| {
            uncertain = true;
            reason
        },
    );
    assert_eq!(notices, u64::from(running && end >= notice));
    batch.installation.stopping += notices;
    batch.record("cancel answer", (id, notices, end, uncertain));
    if end < wire.len() {
        assert!(received.is_err() && uncertain);
        batch.installation.cancel_cuts += 1;
        return;
    }
    match received.unwrap() {
        Answer::Ended { reaped } => {
            assert!(running && reaped.reached() && !reaped.left());
            assert_eq!(reaped.id, id);
            assert!(reaped.failed.is_none());
            clients.additional(spec.seed);
            batch.installation.cancel_copies += 1;
        }
        Answer::Unstarted => {
            assert!(!running);
            batch.installation.cancelled_builds += 1;
        }
        _ => unreachable!("these jobs belong to the same build and release their sandboxes"),
    }
}
