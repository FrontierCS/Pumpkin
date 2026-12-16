use std::ops::ControlFlow;
use std::time::Duration;

use controller_link::follow::{self, Finished, Follower, Message, Output};
use controller_link::retry::Retries;
use controller_link::stream::Unanswered;
use sha2::{Digest as _, Sha256};

use super::driver::Record;
use super::{Access, Batch, Files, Phase, Spec, cancel, copy};

pub(super) enum Audience {
    Local,
    Controller {
        watchers: Vec<Watch>,
        copies: Box<copy::Clients>,
        stopping: Option<cancel::Stopping>,
    },
}

impl Audience {
    pub(super) fn new(spec: &Spec, batch: &mut Batch) -> Self {
        match spec.access {
            Access::Local => {
                batch.installation.local += 1;
                Self::Local
            }
            Access::Controller(count) => {
                batch.installation.watchers += count as u64;
                let watchers = (0..count).map(|id| Watch::new(spec, id)).collect();
                let copies = copy::Clients::new(spec.run.as_str(), spec.seed, count);
                Self::Controller {
                    watchers,
                    copies: Box::new(copies),
                    stopping: None,
                }
            }
        }
    }

    pub(super) fn copying(&self) -> bool {
        matches!(self, Self::Controller { copies, .. } if copies.copying())
    }

    pub(super) fn signalled(&mut self) {
        if let Self::Controller { stopping, .. } = self {
            assert!(stopping.replace(cancel::Stopping::sent()).is_none());
        }
    }

    pub(super) fn cancelled(&mut self, spec: &Spec, batch: &mut Batch) {
        if let Self::Controller {
            stopping, copies, ..
        } = self
        {
            cancel::finish(spec, stopping.take(), copies, batch);
        }
    }

    pub(super) fn wait_again(&mut self, now: Duration) {
        // The operator asks each user to wait again after the manual reap.
        if let Self::Controller { watchers, .. } = self {
            for watcher in watchers {
                watcher.later = Some(now + watcher.latency);
            }
        }
    }

    pub(super) fn advance(
        &mut self,
        now: Duration,
        log: &[u8],
        phase: &Phase<'_>,
        batch: &mut Batch,
    ) -> Option<Duration> {
        let Self::Controller {
            watchers, copies, ..
        } = self
        else {
            return None;
        };
        let mut wakes = Vec::new();
        for watcher in watchers.iter_mut() {
            let done = watcher.done();
            let shown = watcher.shown;
            wakes.extend(watcher.advance(now, log, phase, batch));
            if let Phase::Started(driver) = phase {
                if !done && watcher.done() {
                    copies.request(watcher.id);
                }
                if matches!(driver.record, Record::Live) && watcher.shown > shown {
                    batch.installation.live_messages += 1;
                }
            }
        }
        if let Phase::Started(driver) = phase {
            wakes.extend(copies.advance(now, driver.record.as_ref(), batch));
            for watcher in watchers {
                wakes.extend(watcher.revisit(now, copies, batch));
            }
        }
        wakes.into_iter().min()
    }

    pub(super) fn check(&self, log: &[u8], record: Option<(&Files, bool)>) {
        let Self::Controller {
            watchers,
            copies,
            stopping,
        } = self
        else {
            return;
        };
        assert!(stopping.is_none());
        for watcher in watchers {
            assert!(watcher.done() && watcher.later.is_none());
            assert_eq!(watcher.log, log);
        }
        if let Some((files, clean)) = record {
            copies.check(files, clean);
        } else {
            copies.check_unstarted();
        }
    }
}

pub(super) struct Watch {
    id: usize,
    state: Link,
    at: Duration,
    later: Option<Duration>,
    latency: Duration,
    cuts: Vec<u8>,
    lose_end: bool,
    retries: Retries,
    follower: Follower,
    log: Vec<u8>,
    shown: usize,
    asked: bool,
}

enum Link {
    Connect,
    Reading { offset: usize, after_cut: bool },
    Live(usize),
    Done,
}

impl Watch {
    fn new(spec: &Spec, id: usize) -> Self {
        let bits = Sha256::new_with_prefix(b"follow")
            .chain_update(spec.seed.to_le_bytes())
            .chain_update((id as u64).to_le_bytes())
            .finalize();
        let latency = Duration::from_millis(1 + u64::from(bits[0] % 20));
        let cuts = bits[4..4 + usize::from(bits[1] % 3)].to_vec();
        Self {
            id,
            state: Link::Connect,
            later: None,
            at: spec.arrival + Duration::from_millis(u64::from(bits[2])),
            latency,
            cuts,
            lose_end: bits[3].is_multiple_of(2),
            retries: Retries::default(),
            follower: Follower::default(),
            log: Vec::new(),
            shown: 0,
            asked: false,
        }
    }

    fn done(&self) -> bool {
        matches!(self.state, Link::Done)
    }

    fn revisit(
        &mut self,
        now: Duration,
        copies: &copy::Clients,
        batch: &mut Batch,
    ) -> Option<Duration> {
        let at = self.later?;
        if now < at {
            return Some(at);
        }
        let settled = copies.local(self.id)?;
        assert!(self.done());
        self.later = None;
        batch.installation.later_waits += 1;
        batch.record("wait again", (self.id, now, settled));
        if settled {
            batch.installation.local_reuse += 1;
            return None;
        }
        self.state = Link::Connect;
        self.log.clear();
        self.follower = Follower::default();
        self.retries.progress();
        self.shown = 0;
        self.asked = false;
        self.at = now + self.latency;
        Some(self.at)
    }

    fn advance(
        &mut self,
        now: Duration,
        log: &[u8],
        phase: &Phase<'_>,
        batch: &mut Batch,
    ) -> Option<Duration> {
        if self.done() {
            return None;
        }
        if self.at > now {
            return Some(self.at);
        }
        if matches!(self.state, Link::Connect) {
            let offset = self
                .follower
                .request(|bytes, retry| {
                    assert_eq!(retry, self.asked);
                    assert_eq!(bytes, self.log.len() as u64);
                    Ok(usize::try_from(bytes).unwrap())
                })
                .unwrap();
            self.state = Link::Reading {
                offset,
                after_cut: self.asked,
            };
            self.asked = true;
        }
        if let Link::Reading { offset, after_cut } = &mut self.state {
            if *offset < log.len() {
                let item = Message::Logged(&log[*offset..]);
                *offset = log.len();
                return self.deliver(now, item, log, batch);
            }
            match phase {
                Phase::Building(_) | Phase::Queued(_) => return None,
                Phase::Rejected => return self.deliver(now, Message::Unstarted, log, batch),
                Phase::Started(driver) if *after_cut || matches!(driver.record, Record::Live) => {
                    self.state = Link::Live(0);
                }
                Phase::Started(_) => {}
            }
        }
        let Phase::Started(driver) = phase else {
            unreachable!("the server found the run while following the build")
        };
        if let Link::Live(milestone) = &mut self.state {
            if *milestone < driver.lines {
                *milestone += 1;
                let text = format!("durable line {milestone}");
                return self.deliver(now, Message::Said(&text), log, batch);
            }
            assert_eq!(self.shown, driver.lines);
        }
        if matches!(driver.record, Record::Live | Record::Reaping(_)) {
            return None;
        }
        let message = Message::Ran { writer: None };
        self.deliver(now, message, log, batch)
    }

    fn deliver(
        &mut self,
        now: Duration,
        message: Message<'_>,
        expected: &[u8],
        batch: &mut Batch,
    ) -> Option<Duration> {
        let terminal = matches!(message, Message::Ran { .. } | Message::Unstarted);
        let started = matches!(message, Message::Ran { .. });
        let mut wire = Vec::new();
        follow::write(&mut wire, message).unwrap();
        let cut = if let Some(position) = self.cuts.pop() {
            let positions = usize::from(u8::MAX) + 1;
            Some(usize::from(position) * wire.len() / positions)
        } else if terminal && std::mem::take(&mut self.lose_end) {
            Some(wire.len() - 1)
        } else {
            None
        };
        if let Some(at) = cut {
            wire.truncate(at);
        }
        let seen = self.log.len() + self.shown;
        let mut progress = false;
        let result = self.follower.read(
            &mut wire.as_slice(),
            |output| match output {
                Output::Logged(bytes) => self.log.extend_from_slice(bytes),
                Output::Said(message) => {
                    self.shown += 1;
                    assert_eq!(message, format!("durable line {}", self.shown));
                }
                Output::EndLine => {}
            },
            &mut || progress = true,
        );
        assert_eq!(progress, seen < self.log.len() + self.shown);
        assert!(expected.starts_with(&self.log));
        batch.record("follow", (self.id, now, cut, progress, terminal));
        self.at = now + self.latency;
        match result {
            Ok(ControlFlow::Continue(())) => {
                assert!(!terminal && cut.is_none());
                if progress {
                    self.retries.progress();
                } else {
                    batch.installation.repeated += 1;
                }
            }
            Ok(ControlFlow::Break(Ok(ending))) => {
                assert!(terminal && cut.is_none());
                assert!(matches!(
                    (ending, started),
                    (Finished::Ran { writer: None }, true) | (Finished::Unstarted, false)
                ));
                assert_eq!(self.log, expected);
                batch.installation.followed += 1;
                self.state = Link::Done;
                return None;
            }
            Err(Unanswered::Unreached(_)) if cut.is_some() => {
                assert!(!progress);
                batch.installation.follow_cuts += 1;
                self.at += self.retries.delay().unwrap();
                self.state = Link::Connect;
            }
            _ => unreachable!("a valid follow stream can only end, continue or be cut"),
        }
        Some(self.at)
    }
}
