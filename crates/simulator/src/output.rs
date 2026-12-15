//! Generate the calls before the run. Replay them in the order that sandboxd
//! received complete requests, independently of the driver's decisions.

use std::collections::{BTreeMap, BTreeSet};

use decision::WorkEnd;
use runtime::{Observation, OutputCall, Simulation};
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::ExitStatus;
use schema::sandbox::op::{CallReply, OpReply, OutputReply, Receipt};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{Answer, Batch, Case, Fault, ROLES, Replies};

#[derive(Default, Serialize)]
pub(super) struct Stats {
    replaced: u64,
    refused_replacement: u64,
    refused_after_lock: u64,
    finish_absent: u64,
    interrupted_replacement: u64,
    finish_saved: u64,
    raced: [u64; 2],
    raced_without_grace: u64,
}

#[derive(Clone, Copy)]
pub(super) enum Call {
    Save(Answer),
    Draft(Answer),
    Submit(Answer),
    Invalid(Answer),
    Finish,
}

impl Call {
    fn check_storage(self, report: &Simulation) -> Sha256Digest {
        let bytes = match self {
            Self::Save(a) | Self::Draft(a) | Self::Submit(a) => a.bytes(),
            Self::Finish => Vec::new(),
            Self::Invalid(_) => unreachable!("an invalid request cannot save a payload"),
        };
        let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&bytes)));
        assert_eq!(
            report.payloads.get(&digest).map(AsRef::as_ref),
            Some(bytes.as_slice()),
            "immutable saved bytes"
        );
        digest
    }

    pub(super) fn request(self) -> OutputCall {
        let grant = Name::from_static;
        match self {
            Self::Submit(a) | Self::Draft(a) => {
                OutputCall::submit(grant("final"), a.bytes(), matches!(self, Self::Submit(_)))
            }
            Self::Invalid(a) => OutputCall {
                grant: grant("final"),
                arguments: BTreeMap::from([(grant("finalize"), "yes".into())]),
                payload: a.bytes(),
            },
            Self::Save(a) => OutputCall {
                grant: grant("save"),
                arguments: BTreeMap::new(),
                payload: a.bytes(),
            },
            Self::Finish => OutputCall {
                grant: grant("finish"),
                arguments: BTreeMap::new(),
                payload: Vec::new(),
            },
        }
    }
}

impl Case {
    pub(super) fn replies(&self, received: &[OpReply]) -> Replies {
        let work = self.workload;
        let expected = OpReply::Call(CallReply::Output(OutputReply {
            returned: Receipt::Accepted,
            remaining_seconds: work.grace.min(work.deadline - 1),
        }));
        let mut replies = Replies::default();
        for reply in received {
            if matches!(self.fault, Some(Fault::PauseModel(_)))
                && let OpReply::Ops(ops) = reply
            {
                assert_eq!(ops.role.as_str(), ROLES[0]);
                continue;
            }
            if self.shared()
                && matches!(
                    reply,
                    OpReply::Ops(_)
                        | OpReply::Status(_)
                        | OpReply::Call(CallReply::Job(_))
                        | OpReply::Refused { busy: true, .. }
                )
            {
                continue;
            }
            if let OpReply::Refused {
                busy: false,
                message,
            } = reply
            {
                assert_ne!(message, "");
                replies.refused += 1;
            } else if let OpReply::Call(CallReply::Output(OutputReply {
                returned: Receipt::Stored,
                remaining_seconds,
            })) = reply
            {
                assert_eq!(*remaining_seconds, work.deadline - 1);
                replies.stored += 1;
            } else {
                assert_eq!(*reply, expected);
                replies.accepted += 1;
            }
        }
        replies
    }

    fn cut_output(&self) -> bool {
        matches!(self.fault, Some(Fault::StallOutput | Fault::TruncateOutput))
    }

    pub(super) fn race(&self) -> bool {
        self.model.is_none()
            && self.fault.is_none()
            && !self.shared()
            && self.runners == 0
            && self.answers[0].length <= self.workload.limit
            && self.driver_seed.is_multiple_of(5)
    }

    // A stop can leave an issued call without a response. Check every reply
    // that made it back to a local client against the prefix that was sent.
    pub(super) fn check_prefix(&self, report: &Simulation, replies: &Replies) {
        let mut seen = Replies::default();
        for i in 0..self.workload.agents {
            let calls = self.history(i);
            let Observed { sent, mut read, .. } = observed(report, i as u64);
            let mut selection = Expected::default();
            let mut stats = Stats::default();
            let race = i == 0 && self.race();
            for (ordinal, &index) in sent.iter().enumerate() {
                if !race {
                    assert_eq!(index, ordinal);
                }
                let expected = selection.apply(calls[index], self.workload.limit, &mut stats);
                if let Some(receipt) = read.remove(&index) {
                    assert_eq!(receipt, expected);
                    seen.count(receipt);
                } else {
                    assert!(race || ordinal + 1 == sent.len());
                }
            }
            assert!(read.is_empty());
        }
        assert_eq!(replies, &seen);
        if self.model.is_some() {
            assert_eq!(seen.stored, 1);
        }
    }

    pub(super) fn history(&self, i: usize) -> Vec<Call> {
        use Call::{Draft, Finish, Invalid, Save, Submit};
        let answer = self.answers[i];
        let prior = Answer {
            vertices: answer.vertices ^ 15,
            length: 5,
        };
        if i == 0 {
            if let Some(model) = self.model {
                return if !model.finalized() {
                    vec![Draft(answer), Submit(prior)]
                } else if self.fault == Some(Fault::Publish) {
                    vec![Draft(answer), Submit(answer)]
                } else {
                    vec![Draft(prior), Submit(answer)]
                };
            }
            if self.race() {
                return match self.driver_seed % 4 {
                    _ if self.workload.grace == 0 => vec![Submit(prior), Submit(answer)],
                    0 => vec![Save(prior), Save(answer)],
                    1 => vec![Save(prior), Finish],
                    _ => vec![Submit(prior), Submit(answer)],
                };
            }
            if self.cut_output() && self.driver_seed % 2 == 1 {
                return vec![Draft(prior), Submit(answer)];
            }
        }
        if self.fault.is_some()
            || self.model.is_some()
            || (i == 0 && self.shared())
            || answer.length > self.workload.limit
        {
            return vec![Submit(answer)];
        }
        let draw = Sha256::digest((self.driver_seed ^ i as u64).to_le_bytes());
        let mut calls = Vec::new();
        for &n in &draw[1..=usize::from(draw[0] % 5)] {
            let value = Answer {
                vertices: n & 15,
                length: if n & 16 == 0 { 5 } else { 0 },
            };
            calls.push(match n >> 6 {
                0 => Invalid(value),
                1 if self.workload.limit <= 4096 => Submit(Answer {
                    length: self.workload.limit + 1,
                    ..value
                }),
                2 => Save(value),
                _ => Draft(value),
            });
        }
        let last = match draw[6] {
            _ if self.runners > 0 => Submit(answer),
            0..=47 => Finish,
            48..=79 => Invalid(answer),
            80..=111 => Save(answer),
            _ => Submit(answer),
        };
        calls.push(last);
        if matches!(last, Submit(_) | Finish) && self.workload.grace > 0 && draw[7] < 96 {
            calls.push(Save(prior));
        }
        calls
    }
}

#[derive(Default)]
pub(super) struct Expected {
    pub selected: Option<Answer>,
    pub locked: bool,
}

impl Expected {
    fn apply(&mut self, call: Call, limit: usize, stats: &mut Stats) -> Option<Receipt> {
        if self.locked {
            stats.refused_after_lock += 1;
            return None;
        }
        match call {
            Call::Finish => {
                if self.selected.is_some() {
                    stats.finish_saved += 1;
                } else {
                    stats.finish_absent += 1;
                }
                self.locked = true;
            }
            Call::Draft(a) | Call::Save(a) | Call::Submit(a) if a.length <= limit => {
                if let Some(old) = self.selected.replace(a)
                    && old.bytes() != a.bytes()
                {
                    stats.replaced += 1;
                }
                self.locked = matches!(call, Call::Submit(_));
            }
            _ => {
                stats.refused_replacement += u64::from(self.selected.is_some());
                return None;
            }
        }
        Some(if self.locked {
            Receipt::Accepted
        } else {
            Receipt::Stored
        })
    }
}

#[derive(Default)]
pub(super) struct Checked {
    pub replies: Replies,
    pub locked: Vec<u64>,
    pub stored: BTreeSet<Sha256Digest>,
}

impl Checked {
    pub(super) fn agent(
        &mut self,
        case: &Case,
        report: &Simulation,
        i: usize,
        end: &WorkEnd,
        batch: &mut Batch,
    ) -> Expected {
        let slot = i as u64;
        let mut calls = case.history(i);
        let interrupted = i == 0 && case.model.is_some_and(|m| !m.finalized());
        if interrupted {
            calls.truncate(1);
        }
        let mut exchange = observed(report, slot);
        let race = i == 0 && case.race();
        let order = exchange.order(case, calls.len(), race, &mut batch.outputs);
        let mut expected = Expected::default();
        let mut exit = 0;
        for index in order {
            let call = calls[index];
            let receipt = expected.apply(call, case.workload.limit, &mut batch.outputs);
            if let Call::Save(a) | Call::Draft(a) | Call::Invalid(a) | Call::Submit(a) = call {
                *batch
                    .payloads
                    .entry(a.size_class(case.workload.limit))
                    .or_default() += 1;
            }
            let got = exchange.read.remove(&index);
            if got.is_some() || case.workload.grace != 0 || receipt != Some(Receipt::Accepted) {
                assert_eq!(got, Some(receipt), "agent {i} output request {index}");
            }
            exit = i32::from(receipt.is_none() && !race);
            self.replies.count(receipt);
            if receipt.is_some() {
                self.stored.insert(call.check_storage(report));
            }
        }
        assert!(exchange.read.is_empty());
        if expected.locked {
            self.locked.push(slot);
        }
        if !interrupted && !case.cut_output() {
            let reason = if expected.locked && case.workload.grace == 0 {
                WorkEnd::Finalized
            } else {
                WorkEnd::AgentExited(ExitStatus::Code(exit))
            };
            assert_eq!(*end, reason);
        }
        expected
    }
}

#[derive(Default)]
struct Observed {
    sent: Vec<usize>,
    read: BTreeMap<usize, Option<Receipt>>,
    overlap: bool,
}

impl Observed {
    fn order(&self, case: &Case, count: usize, race: bool, stats: &mut Stats) -> Vec<usize> {
        let mut order: Vec<_> = (0..count).collect();
        if race {
            if self.sent.first() == Some(&1) {
                order.reverse();
            }
            stats.raced[order[0]] += u64::from(self.overlap);
            if case.workload.grace == 0 {
                // Both clients try to lock. Freeze may beat the loser's request or reply.
                stats.raced_without_grace += u64::from(self.overlap);
                assert!(self.sent == order || self.sent == order[..1]);
                if !self.read.contains_key(&order[1]) {
                    order.truncate(1);
                }
                return order;
            }
        }
        assert_eq!(self.sent, order, "requests completed at sandboxd");
        if case.cut_output() {
            order.pop().unwrap();
            stats.interrupted_replacement += u64::from(!order.is_empty());
        }
        order
    }
}

fn observed(report: &Simulation, agent: u64) -> Observed {
    let mut result = Observed::default();
    for (_, event) in &report.trace {
        match *event {
            Observation::OutputSent { slot, index } if slot == agent => {
                result.overlap |= result.sent.len() > result.read.len();
                result.sent.push(index);
            }
            Observation::OutputRead {
                slot,
                index,
                receipt,
            } if slot == agent => {
                assert!(result.read.insert(index, receipt).is_none());
            }
            _ => {}
        }
    }
    result
}

impl Replies {
    fn count(&mut self, receipt: Option<Receipt>) {
        match receipt {
            Some(Receipt::Accepted) => self.accepted += 1,
            Some(Receipt::Stored) => self.stored += 1,
            None => self.refused += 1,
        }
    }
}
