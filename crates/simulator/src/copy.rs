//! A controller serves only a released record. A reap may run between
//! requests, including between sending the record and noting its copy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use controller_link::record::{self, Destination as _, Entries, Revision, Source, Stamp};
use controller_link::retry::{self, Attempt, Retries};
use controller_link::stream::Unanswered;
use memory::{Memory, stamp};
use retention::records;
use runtime::Simulation;
use schema::ir::Mode;
use schema::sandbox::tree_mode;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::Batch;

mod clients;
mod memory;
mod orders;
pub(super) use clients::{ClientStats, Clients, SourceState};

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
    stale_by_order: [u64; 3],
}

type Files = BTreeMap<PathBuf, Vec<u8>>;

struct Copied {
    at: Duration,
    revision: Revision,
}

struct Record<'a> {
    run: &'a str,
    files: &'a Files,
}

impl<'a> Source for Record<'a> {
    type File = &'a [u8];

    fn root(&self) -> &Path {
        Path::new(self.run)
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

impl Record<'_> {
    fn current(&self, revision: &Revision) -> bool {
        revision
            .matches(|path| Ok(self.files.get(path).map(Vec::as_slice)))
            .unwrap()
    }

    fn settled(&self) -> bool {
        let inventory = || super::record::inventory(self.files, self.run);
        super::record::settled(self.files, self.run, inventory)
    }

    fn note(&self, copied: &mut Option<Copied>, revision: &Revision, now: Duration) -> bool {
        if !self.current(revision) {
            return false;
        }
        *copied = Some(Copied {
            at: now,
            revision: revision.clone(),
        });
        true
    }

    fn prunable(&self, copied: Option<&Copied>, now: Duration) -> bool {
        let job = records::Record {
            copied: copied.map(|marker| UNIX_EPOCH + marker.at),
            running: false,
            recorded: !self.files.is_empty(),
        };
        job.expired(UNIX_EPOCH + now)
            && copied.is_some_and(|marker| self.current(&marker.revision))
            && self.settled()
    }

    fn transfer(
        &self,
        client: &mut Memory,
        cut: Option<u8>,
        progress: &mut dyn FnMut(),
        previous: Option<&Files>,
    ) -> Attempt<Revision, ()> {
        let visible = client.has_record();
        let request = |held: &[u8]| {
            let mut wire = Vec::new();
            record::send(&mut wire, self, held).unwrap();
            if let Some(at) = cut {
                interrupt(&mut wire, at);
            }
            Ok(std::io::Cursor::new(wire))
        };
        match record::transfer(client, progress, request) {
            Ok(Ok(received)) => {
                assert!(
                    client.files == *self.files,
                    "a completed copy must match the entire source"
                );
                assert!(self.current(&received.revision));
                Attempt::Done(received.revision)
            }
            Err(Unanswered::Unreached(reason)) => {
                assert_eq!(client.has_record(), visible);
                let old = |name: &Path| previous.and_then(|files| files.get(name));
                assert!(client.files.iter().all(|(name, data)| {
                    self.files.get(name) == Some(data) || old(name) == Some(data)
                }));
                if visible {
                    for name in record::MUTABLE.map(Path::new) {
                        assert_eq!(
                            client.files.get(name),
                            old(name),
                            "partial refresh of {}",
                            name.display()
                        );
                    }
                }
                Attempt::Cut { reason, at: () }
            }
            Ok(Err(error)) | Err(Unanswered::Failed(error)) => {
                unreachable!("an interrupted record is the only simulated copy failure: {error}")
            }
        }
    }
}

fn exchange(files: &mut Files, other: &mut Files) {
    for name in record::MUTABLE {
        let path = Path::new(name);
        let next = other.remove_entry(path);
        if let Some((key, bytes)) = files.remove_entry(path) {
            other.insert(key, bytes);
        }
        files.extend(next);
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
    record: &Record<'_>,
    client: &mut Memory,
    cuts: &[u8],
    previous: Option<&Files>,
    batch: &mut Batch,
    now: &mut Duration,
) -> Revision {
    let mut cuts = cuts.iter();
    let request = |progress: &mut (dyn FnMut() + Send)| {
        let cut = cuts.next().copied();
        batch.copies.cuts += u64::from(cut.is_some());
        batch.record("copy", cut);
        Ok(record.transfer(client, cut, progress, previous))
    };
    let Attempt::Done(revision) = retry::run(request, |_, delay, _| *now += delay).unwrap() else {
        unreachable!("fewer cuts than the retry budget")
    };
    batch.record("received", (&revision, *now));
    revision
}

const KEPT: Duration = Duration::from_hours(24 * retention::KEPT_DAYS);
const LATER: Duration = KEPT.saturating_add(Duration::from_secs(1));

fn released(run: &str, report: &Simulation, batch: &mut Batch) -> bool {
    let inventory = super::record::inventory(&report.files, run);
    batch.pending_launches += inventory
        .slots
        .values()
        .filter(|receipt| matches!(receipt, ownership::Receipt::Launch { .. }))
        .count() as u64;
    super::record::released(report, &inventory)
}

pub(super) fn check(seed: u64, report: Simulation, batch: &mut Batch) {
    let random = Sha256::new_with_prefix(b"copy")
        .chain_update(seed.to_le_bytes())
        .finalize();
    let run = "simulation";
    let clean = released(run, &report, batch);
    let mut files = report.files;
    for (digest, bytes) in report.payloads {
        files.insert(Path::new("payloads").join(digest.hex()), bytes.into_vec());
    }
    let mut client = Memory::default();
    let mut copied = None;
    let mut now = Duration::ZERO;
    let mut previous = report.before_reap;
    if let Some(history) = &mut previous {
        exchange(&mut files, history);
        let record = Record { run, files: &files };
        let old = copy(
            &record,
            &mut client,
            &random[4..4 + usize::from(random[0] % 3)],
            None,
            batch,
            &mut now,
        );
        assert!(!record.settled());
        let delayed = random[1] < 128;
        if !delayed {
            assert!(record.note(&mut copied, &old, now));
        }
        exchange(&mut files, history);
        let record = Record { run, files: &files };
        assert!(files != client.files, "recovery should change the source");
        if random[31] < 32 {
            orders::check(&client.files, &old, &record, clean, batch);
        }
        assert!(
            !record.note(&mut copied, &old, now),
            "an old copy acknowledged the reap"
        );
        now += LATER;
        assert!(!record.prunable(copied.as_ref(), now));
        batch.copies.delayed += u64::from(delayed);
        batch.copies.refreshed += 1;
        batch.record("reaped", delayed);
    }
    let record = Record { run, files: &files };
    let revision = copy(
        &record,
        &mut client,
        &random[8..8 + usize::from(random[2] % 4)],
        previous.as_ref(),
        batch,
        &mut now,
    );
    assert_eq!(record.settled(), clean);
    let noted = acknowledge(&record, &mut copied, &revision, &mut now, random[3], batch);
    assert!(!record.prunable(copied.as_ref(), now + KEPT));
    let removed = record.prunable(copied.as_ref(), now + LATER);
    assert_eq!(removed, noted && clean);
    batch.record("prune", removed);
    if removed {
        files.clear();
        assert!(client.has_record());
        batch.copies.pruned += 1;
    } else {
        batch.copies.retained += 1;
    }
}

fn acknowledge(
    record: &Record<'_>,
    copied: &mut Option<Copied>,
    revision: &Revision,
    now: &mut Duration,
    draw: u8,
    batch: &mut Batch,
) -> bool {
    let mut attempts = 0;
    let start = *now;
    let mut retries = Retries::default();
    let confirmed = loop {
        attempts += 1;
        if draw >= 32 {
            assert!(record.note(copied, revision, *now));
            if draw >= 96 || draw >= 64 && attempts == 3 {
                break true;
            }
        }
        let Some(delay) = retries.delay() else {
            break false;
        };
        *now += delay;
    };
    assert_eq!(confirmed, draw >= 64);
    let delivered = draw >= 32;
    batch.copies.lost_ack += u64::from(!delivered);
    batch.copies.lost_replies += u64::from(delivered && !confirmed);
    batch.copies.repeated_ack += u64::from(confirmed && attempts > 1);
    let elapsed = now.checked_sub(start).unwrap();
    batch.record("ack", (attempts, elapsed, delivered, confirmed));
    delivered
}
