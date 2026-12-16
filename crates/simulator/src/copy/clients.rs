use std::path::Path;
use std::time::Duration;

use controller_link::record::{self, Destination as _, Revision};
use controller_link::retry::{self, Attempt, Retries};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::{Batch, Copied, Files, KEPT, LATER, Memory, Record};

#[derive(Default, Serialize)]
pub(crate) struct ClientStats {
    copies: u64,
    cuts: u64,
    refreshed: u64,
    refresh_cuts: u64,
    delayed: u64,
    lost_ack: u64,
    lost_replies: u64,
    stale_ack: u64,
    accepted: u64,
    confirmed: u64,
    pruned: u64,
    retained: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum SourceState<T> {
    Live,
    Lost(T),
    Reaping(T),
    Ended { files: T, before: Option<T> },
}

impl<T> SourceState<T> {
    pub(crate) fn as_ref(&self) -> SourceState<&T> {
        match self {
            Self::Live => SourceState::Live,
            Self::Lost(files) => SourceState::Lost(files),
            Self::Reaping(files) => SourceState::Reaping(files),
            Self::Ended { files, before } => SourceState::Ended {
                files,
                before: before.as_ref(),
            },
        }
    }
}

impl<'a> SourceState<&'a Files> {
    fn files(self) -> Option<&'a Files> {
        match self {
            Self::Live | Self::Reaping(_) => None,
            Self::Lost(files) | Self::Ended { files, .. } => Some(files),
        }
    }

    // The lock excludes new requests, but earlier responses can still arrive.
    fn sent(self, before_reap: bool) -> &'a Files {
        match self {
            Self::Reaping(old)
            | Self::Ended {
                before: Some(old), ..
            } if before_reap => old,
            _ => self.files().unwrap(),
        }
    }
}

pub(crate) struct Clients {
    run: String,
    actors: Vec<Client>,
    copied: Option<Copied>,
    fate: Fate,
}

#[derive(PartialEq, Eq)]
enum Fate {
    Waiting,
    Retained,
    Pruned,
}

impl Clients {
    pub(crate) fn new(run: &str, seed: u64, count: usize) -> Self {
        assert_ne!(count, 0);
        Self {
            run: run.into(),
            actors: (0..count).map(|id| Client::new(seed, id)).collect(),
            copied: None,
            fate: Fate::Waiting,
        }
    }

    pub(crate) fn additional(&mut self, seed: u64) {
        assert!(self.fate != Fate::Pruned);
        let mut client = Client::new(seed, self.actors.len());
        client.begin();
        self.actors.push(client);
    }

    pub(crate) fn request(&mut self, id: usize) {
        let client = &mut self.actors[id];
        assert!(matches!(client.step, Step::Idle));
        assert!(self.fate != Fate::Pruned);
        client.begin();
    }

    pub(crate) fn local(&self, id: usize) -> Option<bool> {
        let client = &self.actors[id];
        if !matches!(client.step, Step::Idle) || !client.memory.has_record() {
            return None;
        }
        let local = Record {
            run: &self.run,
            files: &client.memory.files,
        };
        Some(local.settled())
    }

    pub(crate) fn advance(
        &mut self,
        now: Duration,
        source: SourceState<&Files>,
        batch: &mut Batch,
    ) -> Option<Duration> {
        if self.fate == Fate::Pruned {
            return None;
        }
        let mut server = Server {
            run: &self.run,
            source,
            copied: &mut self.copied,
            batch,
        };
        let wake = self
            .actors
            .iter_mut()
            .filter_map(|client| client.advance(now, &mut server))
            .min();
        assert!(wake.is_none_or(|at| at > now));
        let (Some(files), Some(marker)) = (source.files(), &self.copied) else {
            return wake;
        };
        let record = Record {
            run: &self.run,
            files,
        };
        let remove = record.prunable(Some(marker), now);
        let boundary = marker.at + KEPT;
        if now <= boundary {
            assert!(!remove);
            self.fate = Fate::Waiting;
            let due = if now < boundary {
                boundary
            } else {
                marker.at + LATER
            };
            return Some(wake.map_or(due, |at| at.min(due)));
        }
        if remove {
            assert!(wake.is_none());
            assert!(
                self.actors
                    .iter()
                    .all(|client| client.memory.files == *files)
            );
            self.fate = Fate::Pruned;
            batch.clients.pruned += 1;
            batch.record("pruned", (&self.run, marker.at, now));
        } else if self.fate == Fate::Waiting {
            self.fate = Fate::Retained;
            batch.clients.retained += 1;
            batch.record("retained", (&self.run, marker.at, now));
        }
        wake
    }

    pub(crate) fn check_unstarted(&self) {
        assert!(self.fate == Fate::Waiting && self.copied.is_none());
        for client in &self.actors {
            assert!(matches!(client.step, Step::Idle));
            assert!(client.memory.files.is_empty());
        }
    }

    pub(crate) fn copying(&self) -> bool {
        self.actors
            .iter()
            .any(|client| matches!(client.step, Step::Receive(_)))
    }

    pub(crate) fn check(&self, files: &Files, expected_settled: bool) {
        let record = Record {
            run: &self.run,
            files,
        };
        assert_eq!(record.settled(), expected_settled);
        assert!(self.fate != Fate::Waiting);
        assert_eq!(self.fate == Fate::Pruned, expected_settled);
        assert!(record.current(&self.copied.as_ref().unwrap().revision));
        for client in &self.actors {
            assert!(matches!(client.step, Step::Idle));
            assert!(client.cuts.is_empty() && client.losses.is_empty());
            assert!(
                client.memory.files == *files,
                "client {} holds a different record",
                client.id
            );
        }
    }
}

struct Server<'a> {
    run: &'a str,
    source: SourceState<&'a Files>,
    copied: &'a mut Option<Copied>,
    batch: &'a mut Batch,
}

#[derive(Default)]
struct Client {
    id: usize,
    memory: Memory,
    retries: Retries,
    step: Step,
    at: Duration,
    latency: Duration,
    random: [u8; 32],
    cuts: Vec<u8>,
    losses: Vec<Loss>,
    turns: usize,
}

#[derive(Serialize, Clone, Copy)]
enum Loss {
    Request,
    Reply,
}

#[derive(Default)]
enum Step {
    #[default]
    Idle,
    Send,
    Receive(Reply),
    Acknowledge(Revision),
    Lost(Revision),
    Confirmed,
    Rejected,
}

// The source revision and destination remain fixed for an in-flight response.
// Serialize the bytes when it arrives so the real transfer reads the held files.
struct Reply {
    before_reap: bool,
    cut: Option<u8>,
}

impl Client {
    fn new(seed: u64, id: usize) -> Self {
        let random = Sha256::new_with_prefix(b"controller client")
            .chain_update(seed.to_le_bytes())
            .chain_update((id as u64).to_le_bytes())
            .finalize();
        let latency = match random[2] {
            0..=31 => Duration::from_secs(1 + u64::from(random[3] % 30)),
            _ => Duration::from_millis(1 + u64::from(random[3])),
        };
        Self {
            id,
            latency,
            random: random.into(),
            ..Self::default()
        }
    }

    fn begin(&mut self) {
        self.step = Step::Send;
        self.turns = 0;
        assert!(self.cuts.is_empty() && self.losses.is_empty());
        let random = &self.random;
        self.cuts = random[4..4 + usize::from(random[0] % 4)].to_vec();
        self.losses = random[8..8 + usize::from(random[1] % 4)]
            .iter()
            .map(|b| {
                if b % 2 == 0 {
                    Loss::Request
                } else {
                    Loss::Reply
                }
            })
            .collect();
        self.random = Sha256::digest(random).into();
    }

    fn advance(&mut self, now: Duration, server: &mut Server<'_>) -> Option<Duration> {
        let files = server.source.files();
        if matches!(self.step, Step::Idle) {
            return None;
        }
        if now < self.at {
            return Some(self.at);
        }
        if matches!(server.source, SourceState::Ended { .. }) {
            // Each transfer and acknowledgment has a request and reply per attempt.
            self.turns += 1;
            let attempts = retry::AGAIN.len() + 1;
            let transfer_and_ack = 2;
            let request_and_reply = 2;
            assert!(self.turns <= attempts * transfer_and_ack * request_and_reply);
        }
        let step = std::mem::take(&mut self.step);
        self.at = now + self.latency;
        self.step = match (step, files) {
            (Step::Idle, _) => unreachable!("an idle copy has no pending messages"),
            (pending @ (Step::Send | Step::Acknowledge(_)), None) => {
                self.step = pending;
                self.at = now;
                return None;
            }
            (Step::Send, Some(_)) => {
                let cut = self.cuts.pop();
                server
                    .batch
                    .record("request copy", (server.run, self.id, now, cut));
                Step::Receive(Reply {
                    cut,
                    before_reap: matches!(server.source, SourceState::Lost(_)),
                })
            }
            (Step::Receive(reply), _) => self.receive(now, server, &reply),
            (Step::Acknowledge(revision), Some(files)) => {
                self.acknowledge(now, server, files, revision)
            }
            (Step::Lost(revision), _) => {
                self.at += self.retries.delay().unwrap();
                server
                    .batch
                    .record("retry ack", (server.run, self.id, now, self.at));
                Step::Acknowledge(revision)
            }
            (reply @ (Step::Confirmed | Step::Rejected), _) => {
                self.retries = Retries::default();
                let confirmed = matches!(reply, Step::Confirmed);
                server.batch.clients.confirmed += u64::from(confirmed);
                server
                    .batch
                    .record("ack reply", (server.run, self.id, now, confirmed));
                return None;
            }
        };
        Some(self.at)
    }

    fn receive(&mut self, now: Duration, server: &mut Server<'_>, reply: &Reply) -> Step {
        let files = server.source.files();
        let record = Record {
            run: server.run,
            files: server.source.sent(reply.before_reap),
        };
        let visible = self.memory.has_record();
        let previous = reply.cut.is_some().then(|| {
            record::MUTABLE
                .iter()
                .filter_map(|name| {
                    self.memory
                        .files
                        .get_key_value(Path::new(name))
                        .map(|(key, bytes)| (key.clone(), bytes.clone()))
                })
                .collect()
        });
        let attempt = record.transfer(
            &mut self.memory,
            reply.cut,
            &mut || self.retries.progress(),
            previous.as_ref(),
        );
        let batch = &mut *server.batch;
        if reply.before_reap && files != Some(record.files) {
            batch.clients.delayed += 1;
        }
        match attempt {
            Attempt::Done(revision) => {
                assert!(reply.cut.is_none());
                self.retries = Retries::default();
                batch.clients.copies += 1;
                batch.clients.refreshed += u64::from(visible);
                batch.record("copy delivered", (server.run, self.id, now, &revision));
                Step::Acknowledge(revision)
            }
            Attempt::Cut { .. } => {
                assert!(reply.cut.is_some());
                self.at += self.retries.delay().unwrap();
                batch.clients.cuts += 1;
                batch.clients.refresh_cuts += u64::from(visible);
                batch.record("copy cut", (server.run, self.id, now, self.at));
                Step::Send
            }
        }
    }

    fn acknowledge(
        &mut self,
        now: Duration,
        server: &mut Server<'_>,
        files: &Files,
        revision: Revision,
    ) -> Step {
        let record = Record {
            run: server.run,
            files,
        };
        let loss = self.losses.pop();
        let batch = &mut *server.batch;
        batch.record("acknowledge", (server.run, self.id, now, loss, &revision));
        if matches!(loss, Some(Loss::Request)) {
            batch.clients.lost_ack += 1;
            return Step::Lost(revision);
        }
        let noted = record.note(server.copied, &revision, now);
        assert_eq!(noted, self.memory.files == *record.files);
        batch.clients.accepted += u64::from(noted);
        batch.clients.stale_ack += u64::from(!noted);
        if loss.is_some() {
            batch.clients.lost_replies += 1;
            Step::Lost(revision)
        } else if noted {
            Step::Confirmed
        } else {
            Step::Rejected
        }
    }
}
