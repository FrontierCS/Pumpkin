use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use controller_link::follow::Polls;
use placement::Placed;
use runtime::task::Bodies;
use runtime::{
    Observation, Schedule, Simulation, SimulationCall, SimulationFault as Fault,
    SimulationRecovery, SimulationRun, SimulationScript, SimulationTurn, Stopped,
};
use schema::ir::Name;
use serde_json::{Value, json};

use super::{Batch, Disruption, Files, Spec, copy, task};
use crate::record;

enum Control {
    Pause(Duration),
    Cancel(Duration),
    Quiet,
}

pub(super) type Record = copy::SourceState<Files>;

pub(super) struct Started {
    pub(super) at: Duration,
    pub(super) record: Record,
    index: usize,
    by: Duration,
    control: Control,
    prefix: Vec<u8>,
    polls: Polls,
    check_at: Duration,
    pub(super) lines: usize,
}

impl Spec {
    fn fault(&self) -> Option<Fault> {
        match self.fault {
            Disruption::Clean => None,
            Disruption::Delay => Some(Fault::DelayPayload(self.pause)),
            Disruption::PauseAndCancel => Some(Fault::DelayPayload(self.pause / 2)),
            Disruption::Cancel => Some(Fault::DelayAdmission(self.pause)),
            Disruption::LoseBeforeVerdict | Disruption::Leave => Some(Fault::CrashAfterReply),
            Disruption::LoseAfterVerdict => Some(Fault::CrashAfterVerdict),
            Disruption::Build(_) => unreachable!("a failed build cannot have a driver"),
        }
    }

    fn answer(&self, index: usize) -> (Vec<u8>, u64) {
        let answers = [("0000", 0), ("0001", 1), ("1010", 2)];
        let (bits, score) = answers[index];
        (
            format!("{bits}\n{}/{}\n", self.run.as_str(), task::ROLES[index]).into_bytes(),
            score,
        )
    }

    pub(super) fn start<'w>(
        &self,
        now: Duration,
        placed: &'w Placed,
        bodies: &'w Bodies<'w>,
    ) -> SimulationRun<'w> {
        let recovery = if matches!(self.fault, Disruption::Leave) {
            SimulationRecovery::Leave
        } else {
            SimulationRecovery::ReapAfter(self.reap_after)
        };
        let outputs = (0..self.agents)
            .map(|index| {
                let (payload, _) = self.answer(index);
                let mut calls = Vec::new();
                if index == 0 {
                    calls.push(SimulationCall {
                        grant: Name::from_static("save"),
                        arguments: BTreeMap::new(),
                        payload: format!("draft for {}", self.run.as_str()).into_bytes(),
                    });
                }
                calls.push(SimulationCall::submit(
                    Name::from_static("final"),
                    payload,
                    true,
                ));
                calls
            })
            .collect();
        SimulationRun {
            run: self.run.clone(),
            start: now,
            recovery,
            placed,
            bodies,
            schedule: Schedule {
                seed: self.seed,
                fault: self.fault(),
                reap: None,
            },
            outputs,
            script: SimulationScript::Paced(self.pause),
        }
    }

    fn check_judge(&self, report: &Simulation) {
        let outcome = report.outcome.as_ref().unwrap();
        let rows = outcome.result.as_ref().unwrap().values();
        assert_eq!(rows.len(), self.agents);
        assert_eq!(outcome.agents.len(), self.agents);
        for (index, (agent, (name, value))) in outcome.agents.iter().zip(rows).enumerate() {
            let (answer, score) = self.answer(index);
            assert_eq!(name.as_str(), task::ROLES[index]);
            assert_eq!(value, &json!(score));
            let output = agent.output.as_ref().unwrap();
            assert!(output.finalized);
            assert_eq!(&*report.payloads[&output.payload.digest], answer.as_slice());
        }
    }
}

impl Started {
    pub(super) fn new(spec: &Spec, index: usize, now: Duration, placed: &Placed) -> Self {
        let control = match spec.fault {
            Disruption::PauseAndCancel => Control::Pause(now + spec.pause / 4),
            Disruption::Cancel => Control::Cancel(now + spec.pause / 2),
            _ => Control::Quiet,
        };
        // A healthy run has a finite budget even with neighboring runs down.
        let operator_delay = match spec.fault {
            Disruption::LoseBeforeVerdict | Disruption::LoseAfterVerdict => spec.reap_after,
            _ => Duration::ZERO,
        };
        let mut polls = Polls::default();
        let budget = decision::lasts(placed) + operator_delay + spec.pause;
        Self {
            at: now,
            index,
            record: Record::Live,
            by: now + super::latest(budget),
            control,
            prefix: Vec::new(),
            check_at: now + polls.pause(),
            polls,
            lines: 0,
        }
    }

    pub(super) fn poll(
        &mut self,
        spec: &Spec,
        turn: &mut SimulationTurn<'_, '_>,
        clients: &mut super::clients::Audience,
        batch: &mut Batch,
    ) -> Option<Duration> {
        if matches!(self.record, Record::Ended { .. }) {
            return None;
        }
        assert!(turn.now < self.by, "{} has not finished", spec.run.as_str());
        if !matches!(self.record, Record::Live) {
            return Some(self.by);
        }
        if turn.now >= self.check_at {
            let before = self.lines;
            turn.follow(self.index, |bytes| self.observe(bytes))
                .unwrap();
            if self.lines != before {
                self.polls.restart();
                batch.installation.live_prefixes += 1;
                batch.record("live prefix", (self.index, turn.now, self.lines));
            }
            self.check_at = turn.now + self.polls.pause();
        }
        match self.control {
            Control::Pause(at) if turn.now >= at => {
                assert!(turn.pause(self.index, self.at + spec.pause));
                batch.record("suspend", (self.index, turn.now, self.at + spec.pause));
                batch.installation.paused += 1;
                self.control = Control::Cancel(self.at + spec.pause * 3 / 4);
            }
            Control::Cancel(at) if turn.now >= at => {
                assert!(turn.cancel(self.index));
                clients.signalled();
                batch.record("cancel", (self.index, turn.now));
                batch.installation.cancelled += 1;
                self.control = Control::Quiet;
            }
            _ => {}
        }
        let next = match self.control {
            Control::Pause(at) | Control::Cancel(at) => at,
            Control::Quiet => self.by,
        };
        Some(next.min(self.check_at))
    }

    fn observe(&mut self, bytes: &[u8]) {
        let Some(suffix) = bytes.strip_prefix(&*self.prefix) else {
            unreachable!("the durable prefix changed while following a run");
        };
        assert!(suffix.is_empty() || suffix.last() == Some(&b'\n'));
        self.lines += std::str::from_utf8(suffix).unwrap().lines().count();
        self.prefix.extend_from_slice(suffix);
    }

    pub(super) fn lost(&mut self, files: Files) {
        assert!(matches!(self.record, Record::Live));
        let bytes = &files[Path::new("log.jsonl")];
        self.observe(bytes);
        self.record = Record::Lost(files);
    }

    fn check_outcome(&self, spec: &Spec, report: &Simulation, batch: &mut Batch) {
        let run = spec.run.as_str();
        if let Some(fault) = spec.fault() {
            assert!(
                report
                    .trace
                    .iter()
                    .any(|(_, event)| *event == Observation::Injected(fault)),
                "{run} {fault:?}"
            );
        }
        match spec.fault {
            Disruption::Delay | Disruption::Clean => {
                assert!(matches!(self.record, Record::Live));
                spec.check_judge(report);
            }
            Disruption::Cancel | Disruption::PauseAndCancel => {
                assert!(matches!(self.record, Record::Live));
                assert!(matches!(report.outcome, Err(Stopped::Interrupted(_))));
            }
            Disruption::LoseBeforeVerdict | Disruption::LoseAfterVerdict => {
                assert!(matches!(self.record, Record::Reaping(_)));
                let before = report.before_reap.as_ref().unwrap();
                let path = Path::new("outcome.json");
                if matches!(spec.fault, Disruption::LoseAfterVerdict) {
                    let old: Value = serde_json::from_slice(&before[path]).unwrap();
                    let current: Value = serde_json::from_slice(&report.files[path]).unwrap();
                    assert_eq!(old["cleanup"], "pending");
                    assert_eq!(old["verdict"], current["verdict"]);
                    spec.check_judge(report);
                } else {
                    assert!(!before.contains_key(path) && report.outcome.is_err());
                }
                batch.installation.reaped += 1;
            }
            Disruption::Leave => {
                assert!(matches!(self.record, Record::Lost(_)));
                assert!(report.outcome.is_err() && report.cleanup_error.is_some());
                assert!(!report.files.contains_key(Path::new("outcome.json")));
                batch.installation.abandoned += 1;
            }
            Disruption::Build(_) => unreachable!("a rejected build has no outcome"),
        }
    }

    pub(super) fn end(
        &mut self,
        spec: &Spec,
        now: Duration,
        report: Simulation,
        batch: &mut Batch,
    ) {
        let run = spec.run.as_str();
        assert!(now < self.by, "{run} failed to finish in time");
        assert!(matches!(self.control, Control::Quiet));
        if matches!(spec.fault, Disruption::Delay | Disruption::PauseAndCancel) {
            assert_ne!(self.lines, 0, "{run} exposed no durable log while running");
        }
        if matches!(spec.fault, Disruption::PauseAndCancel) {
            assert!(
                now >= self.at + spec.pause,
                "{run} processed cancellation while paused"
            );
        }
        let log = &report.files[Path::new("log.jsonl")];
        assert_eq!(report.durable, log.len());
        self.observe(log);
        self.check_outcome(spec, &report, batch);
        let settled = !matches!(spec.fault, Disruption::Leave);
        let inventory = record::inventory(&report.files, run);
        assert_eq!(record::released(&report, &inventory), settled);
        assert_eq!(record::settled(&report.files, run, || inventory), settled);
        batch.record("run finished", (run, now));
        batch.additional_run(self.at, &report);
        batch.installation.completed += 1;
        let mut files = report.files;
        for (digest, bytes) in report.payloads {
            files.insert(Path::new("payloads").join(digest.hex()), bytes.into_vec());
        }
        let before = match &mut self.record {
            Record::Reaping(old) => Some(std::mem::take(old)),
            Record::Lost(old) => {
                assert_eq!(*old, files);
                None
            }
            Record::Live => None,
            Record::Ended { .. } => unreachable!("the scheduler returns one result per run"),
        };
        self.record = Record::Ended { files, before };
    }
}
