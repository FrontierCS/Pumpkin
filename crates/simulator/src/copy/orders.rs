//! A send holds the record through its final frame. Neither the send nor a
//! previous acknowledgment changes the files, so each order can reuse the
//! two revisions delivered by the production transfer.

use std::collections::BTreeSet;
use std::time::Duration;

use super::{Attempt, Batch, Files, KEPT, LATER, Memory, Record, Revision};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Send(usize),
    Ack(usize),
    Reap,
}

pub(super) fn check(
    before: &Files,
    old: &Revision,
    after: &Record<'_>,
    clean: bool,
    batch: &mut Batch,
) {
    use Event::{Ack, Reap, Send};
    let lost = Record {
        run: after.run,
        files: before,
    };
    let mut copy = Memory::default();
    let Attempt::Done(new) = after.transfer(&mut copy, None, &mut || {}, None) else {
        unreachable!("an uninterrupted transfer must deliver the recovered record")
    };
    assert!(lost.current(old) && !lost.current(&new));
    assert!(after.current(&new) && !after.current(old));
    let mut orders = BTreeSet::new();
    let mut counts = [0; 3];
    let total = crate::enumerate::all(|choices| {
        let mut sent = [None, None];
        let mut ready = vec![Send(0), Send(1), Reap];
        let mut order = Vec::new();
        let mut now = Duration::ZERO;
        let mut confirmed = None;
        let mut marker = None;
        let mut reaped = false;
        let mut stale = 0;
        let mut fresh = false;
        while !ready.is_empty() {
            let event = ready.swap_remove(choices.index(ready.len()));
            order.push(event);
            now += Duration::from_secs(1);
            match event {
                Send(id) => {
                    fresh |= reaped;
                    sent[id] = Some(if reaped { &new } else { old });
                    ready.push(Ack(id));
                }
                Ack(id) => {
                    let revision = sent[id].take().unwrap();
                    let current = if reaped { after } else { &lost };
                    let expected = !reaped || revision == &new;
                    assert_eq!(current.note(&mut marker, revision, now), expected);
                    if expected {
                        confirmed = Some(now);
                    } else {
                        stale += 1;
                    }
                    assert_eq!(marker.as_ref().map(|m| m.at), confirmed);
                }
                Reap => reaped = true,
            }
        }
        assert!(orders.insert(order));
        assert!(sent.iter().all(Option::is_none));
        assert!(!after.prunable(marker.as_ref(), confirmed.unwrap_or(now) + KEPT));
        assert_eq!(after.prunable(marker.as_ref(), now + LATER), fresh && clean);
        counts[stale] += 1;
    });
    assert_eq!(total, 30);
    assert_eq!(counts, [14, 12, 4]);
    for (total, count) in batch.copies.stale_by_order.iter_mut().zip(counts) {
        *total += count;
    }
    batch.record("copy orders", counts);
}
