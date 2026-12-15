//! A controller serves only a released record. A reap may run between
//! requests, including between sending the record and noting its copy.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use controller_link::record::{self, Destination as _, Entries, Revision, Source, Stamp};
use controller_link::retry::{self, Attempt};
use controller_link::stream::Unanswered;
use memory::{Memory, stamp};
use retention::records;
use runtime::Simulation;
use schema::ir::Mode;
use schema::sandbox::tree_mode;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::Batch;

mod memory;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    cuts: u64,
    refreshed: u64,
    delayed: u64,
    lost_ack: u64,
    repeated_ack: u64,
    lost_replies: u64,
    pruned: u64,
    retained: u64,
}

type Files = BTreeMap<PathBuf, Vec<u8>>;

struct Controller {
    files: Files,
    copied: Option<(Duration, Revision)>,
}

impl<'a> Source for &'a Controller {
    type File = &'a [u8];

    fn root(&self) -> &Path {
        Path::new("simulation")
    }

    fn entries(&self) -> Result<Entries, String> {
        Ok(Entries {
            files: self
                .files
                .iter()
                .map(|(path, bytes)| (path.clone(), stamp(bytes)))
                .collect(),
            ..Entries::default()
        })
    }

    fn readable(&self) -> bool {
        true
    }

    fn open(&self, name: &Path, declared: Stamp) -> Result<(Self::File, Mode), String> {
        let data = &self.files[name];
        assert_eq!(stamp(data), declared);
        Ok((data, tree_mode(0o644)))
    }

    fn verify(&self, _: &Path, _: &Self::File, _: Stamp) -> Result<(), String> {
        Ok(())
    }

    fn writer(&self) -> Option<String> {
        None
    }
}

impl Controller {
    fn current(&self, revision: &Revision) -> bool {
        revision
            .matches(|path| Ok(self.files.get(path).map(Vec::as_slice)))
            .unwrap()
    }

    fn settled(&self) -> bool {
        let get = |name: &str| self.files.get(Path::new(name)).map(Vec::as_slice);
        runtime::settled(
            "simulation",
            get("outcome.json"),
            || {
                ownership::Snapshot::read("simulation", get(ownership::FILE).unwrap())
                    .map_err(|error| error.to_string())
            },
            get("reaps.jsonl").unwrap_or_default(),
        )
        .unwrap()
    }

    fn note(&mut self, revision: &Revision, now: Duration) -> bool {
        if !self.current(revision) {
            return false;
        }
        self.copied = Some((now, revision.clone()));
        true
    }

    fn prunable(&self, now: Duration) -> bool {
        let job = records::Record {
            copied: self.copied.as_ref().map(|(at, _)| UNIX_EPOCH + *at),
            running: false,
            recorded: !self.files.is_empty(),
        };
        job.expired(UNIX_EPOCH + now)
            && self.current(&self.copied.as_ref().unwrap().1)
            && self.settled()
    }

    fn exchange(&mut self, other: &mut Files) {
        for name in record::MUTABLE {
            let path = Path::new(name);
            let next = other.remove_entry(path);
            if let Some((key, bytes)) = self.files.remove_entry(path) {
                other.insert(key, bytes);
            }
            self.files.extend(next);
        }
    }
}

// Serde encodes native names differently on Windows and Unix. Choose
// which frame is interrupted before choosing a byte within that frame.
fn interrupt(wire: &mut Vec<u8>, at: u8) {
    let mut input = wire.as_slice();
    let mut ends = vec![0];
    while schema::frame::read::<serde::de::IgnoredAny>(&mut input)
        .unwrap()
        .is_some()
    {
        ends.push(wire.len() - input.len());
    }
    let index = (ends.len() - 1) * usize::from(at) / 256;
    let start = ends[index];
    let len = ends[index + 1] - start;
    wire.truncate(start + (len - 1) * usize::from(at) / 255);
}

fn copy(
    controller: &Controller,
    client: &mut Memory,
    cuts: &[u8],
    previous: Option<&Files>,
    batch: &mut Batch,
    now: &mut Duration,
) -> Revision {
    let was_visible = client.has_record();
    let mut cuts = cuts.iter();
    let request = |progress: &mut (dyn FnMut() + Send)| {
        let stream = |held: &[u8]| {
            let mut wire = Vec::new();
            record::send(&mut wire, &controller, held).unwrap();
            let cut = cuts.next().copied();
            if let Some(at) = cut {
                interrupt(&mut wire, at);
                batch.copies.cuts += 1;
            }
            batch.record("copy", cut);
            Ok(Cursor::new(wire))
        };
        match record::transfer(client, progress, stream) {
            Ok(result) => result.map(Attempt::Done),
            Err(Unanswered::Unreached(reason)) => {
                assert_eq!(client.has_record(), was_visible);
                assert!(
                    client
                        .0
                        .iter()
                        .all(|(name, data)| controller.files.get(name) == Some(data)
                            || previous.and_then(|old| old.get(name)) == Some(data))
                );
                Ok(Attempt::Cut { reason, at: () })
            }
            Err(Unanswered::Failed(error)) => Err(error),
        }
    };
    let Attempt::Done(received) = retry::run(request, |_, delay, _| *now += delay).unwrap() else {
        unreachable!("fewer cuts than the retry budget")
    };
    assert!(
        client.0 == controller.files,
        "a completed copy must match the entire source"
    );
    assert!(controller.current(&received.revision));
    batch.record("received", (&received.revision, *now));
    received.revision
}

const KEPT: Duration = Duration::from_hours(24 * retention::KEPT_DAYS);
const LATER: Duration = KEPT.saturating_add(Duration::from_secs(1));

pub(super) fn check(seed: u64, report: Simulation, batch: &mut Batch) {
    let random = Sha256::new_with_prefix(b"copy")
        .chain_update(seed.to_le_bytes())
        .finalize();
    let clean = super::record::released(&report);
    let mut controller = Controller {
        files: report.files,
        copied: None,
    };
    for (digest, bytes) in report.payloads {
        controller
            .files
            .insert(Path::new("payloads").join(digest.hex()), bytes.into_vec());
    }
    let mut client = Memory::default();
    let mut now = Duration::ZERO;
    let mut previous = report.before_reap;
    if let Some(history) = &mut previous {
        controller.exchange(history);
        let old = copy(
            &controller,
            &mut client,
            &random[4..4 + usize::from(random[0] % 3)],
            None,
            batch,
            &mut now,
        );
        assert!(!controller.settled());
        let delayed = random[1] < 128;
        if !delayed {
            assert!(controller.note(&old, now));
        }
        controller.exchange(history);
        assert!(
            controller.files != client.0,
            "recovery should change the source"
        );
        assert!(
            !controller.note(&old, now),
            "an old copy acknowledged the reap"
        );
        now += LATER;
        assert!(!controller.prunable(now));
        batch.copies.delayed += u64::from(delayed);
        batch.copies.refreshed += 1;
        batch.record("reaped", delayed);
    }
    let revision = copy(
        &controller,
        &mut client,
        &random[8..8 + usize::from(random[2] % 4)],
        previous.as_ref(),
        batch,
        &mut now,
    );
    assert_eq!(controller.settled(), clean);
    let noted = acknowledge(&mut controller, &revision, &mut now, random[3], batch);
    assert!(!controller.prunable(now + KEPT));
    let removed = controller.prunable(now + LATER);
    assert_eq!(removed, noted && clean);
    batch.record("prune", removed);
    if removed {
        controller.files.clear();
        assert!(client.has_record());
        batch.copies.pruned += 1;
    } else {
        batch.copies.retained += 1;
    }
}

fn acknowledge(
    controller: &mut Controller,
    revision: &Revision,
    now: &mut Duration,
    draw: u8,
    batch: &mut Batch,
) -> bool {
    let mut attempts = 0;
    let elapsed = std::cell::Cell::new(Duration::ZERO);
    let result = retry::run(
        |_| {
            attempts += 1;
            if draw >= 32 {
                assert!(controller.note(revision, *now + elapsed.get()));
                if draw >= 96 || draw >= 64 && attempts == 3 {
                    return Ok(Attempt::Done(()));
                }
            }
            Ok(Attempt::Cut {
                at: (),
                reason: "lost acknowledgment".into(),
            })
        },
        |_, delay, _| elapsed.set(elapsed.get() + delay),
    )
    .unwrap();
    let elapsed = elapsed.get();
    *now += elapsed;
    let confirmed = matches!(result, Attempt::Done(()));
    assert_eq!(confirmed, draw >= 64);
    let delivered = draw >= 32;
    batch.copies.lost_ack += u64::from(!delivered);
    batch.copies.lost_replies += u64::from(delivered && !confirmed);
    batch.copies.repeated_ack += u64::from(confirmed && attempts > 1);
    batch.record("ack", (attempts, elapsed, delivered, confirmed));
    delivered
}
