//! A model request made between saving and finalizing the solver's output.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use decision::{AgentOutcome, WorkEnd};
use route::Cut;
use runtime::{Observation, Simulation, SimulationFault as Fault};
use schema::frame::MAX_BODY_BYTES;
use schema::sandbox::ExitStatus;
use serde::Serialize;
use serde_json::json;

use super::daemon::{Cleanup, Scenario};
use super::incident::{self, Script};
use super::task::Workload;
use super::{Answer, builder};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Exchange {
    Short,
    Unauthorized,
    InvalidKey,
    Quiet,
    IdleRetry,
    Blocked,
    Buffered,
    Concurrent,
    Deadline,
    Exit,
    ExtraData,
    ConnectTimeout,
    Interrupted,
}

impl Exchange {
    fn finalizes(self) -> bool {
        matches!(
            self,
            Self::Short | Self::Quiet | Self::IdleRetry | Self::Blocked | Self::Concurrent
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Model {
    pub(super) exchange: Exchange,
    size: usize,
    pub(super) draft: Answer,
    pub(super) submit: Answer,
}

#[derive(Default, Serialize)]
pub(super) struct Stats {
    exchanges: BTreeMap<Exchange, u64>,
    contended_locks: u64,
    with_driver_fault: u64,
    with_provider_fault: u64,
    saved_for_judge: u64,
    input_tokens: u64,
    output_tokens: u64,
}

impl Model {
    pub(super) fn draw(
        draw: &[u8],
        work: Workload,
        answer: Answer,
        scenario: Scenario,
        fault: Option<Fault>,
    ) -> Option<Self> {
        if answer.length > work.limit || (work.missing_workspace && work.agents == 1) {
            return None;
        }
        // A failed start or an earlier write fault could prevent the request.
        // A single agent can also reach a teardown fault after its exchange.
        let exchange = match (scenario, fault) {
            (Scenario::Clean, Some(Fault::InterruptModel)) => Exchange::Interrupted,
            (Scenario::Clean, Some(Fault::Publish)) => Exchange::Short,
            (_, _) if draw[26] >= 96 => return None,
            (Scenario::Stop(_, Cleanup::Teardown), None) if work.agents == 1 => Exchange::Short,
            (Scenario::Clean | Scenario::FinalDelete, None) => match draw[27] {
                0..=31 => Exchange::Short,
                32..=39 => Exchange::Unauthorized,
                40..=47 => Exchange::InvalidKey,
                48..=87 if work.deadline > 600 => Exchange::Quiet,
                88..=127 if work.deadline > 600 => Exchange::IdleRetry,
                128..=143 if work.deadline > 40 => Exchange::Concurrent,
                144..=167 if work.deadline > 604 => Exchange::Blocked,
                168..=199 => Exchange::Exit,
                200..=223 => Exchange::ExtraData,
                224..=255 => Exchange::ConnectTimeout,
                _ if work.deadline < 305 => Exchange::Deadline,
                _ => Exchange::Short,
            },
            _ => return None,
        };
        let small = usize::from(u16::from_le_bytes([draw[28], draw[29]])) + 1;
        let size = if exchange == Exchange::Quiet {
            MAX_BODY_BYTES + small
        } else {
            small
        };
        let [draft, submit] = if fault == Some(Fault::Publish) {
            [answer, answer]
        } else if exchange.finalizes() {
            [answer.prior(), answer]
        } else {
            [answer, answer.prior()]
        };
        Some(Self {
            exchange,
            size,
            draft,
            submit,
        })
    }

    pub(super) fn script(self) -> Script {
        let (idle, pauses): (_, &[u64]) = match self.exchange {
            Exchange::Unauthorized => return incident::UNAUTHORIZED.script(Duration::ZERO),
            Exchange::InvalidKey => return incident::INVALID_KEY.script(Duration::ZERO),
            Exchange::Short | Exchange::ConnectTimeout => (300, &[0]),
            Exchange::IdleRetry => (300, &[305, 1]),
            Exchange::Blocked | Exchange::Buffered => (300, &[604]),
            Exchange::Concurrent => return Script::concurrent(self.size),
            Exchange::Quiet
            | Exchange::Deadline
            | Exchange::Exit
            | Exchange::ExtraData
            | Exchange::Interrupted => (600, &[305]),
        };
        Script::streaming(idle, pauses, self.size)
    }

    pub(super) fn fault(self) -> Option<Fault> {
        match self.exchange {
            Exchange::Blocked | Exchange::Buffered => {
                Some(Fault::PauseGateway(Duration::from_secs(401)))
            }
            Exchange::Concurrent => Some(Fault::PauseModel(self.pause())),
            Exchange::Exit => Some(Fault::ExitDuringModel),
            Exchange::ExtraData => Some(Fault::ExtraModelData),
            Exchange::ConnectTimeout => Some(Fault::ConnectTimeout),
            _ => None,
        }
    }

    fn pause(self) -> Duration {
        Duration::from_secs(if self.size.is_multiple_of(2) { 5 } else { 40 })
    }

    pub(super) fn check(
        mut self,
        builds: &[builder::Observation],
        report: &Simulation,
        provider_fault: bool,
        stats: &mut Stats,
    ) -> Option<Answer> {
        if self.exchange == Exchange::Blocked && incident::buffered(report) {
            self.exchange = Exchange::Buffered;
        }
        *stats.exchanges.entry(self.exchange).or_default() += 1;
        stats.contended_locks += builds
            .iter()
            .filter(|b| b.event == builder::Event::Contended)
            .count() as u64;
        stats.with_driver_fault += u64::from(
            report
                .trace
                .iter()
                .any(|(_, event)| matches!(event, Observation::Injected(_))),
        );
        stats.with_provider_fault += u64::from(provider_fault);
        self.check_reply(report, stats);
        if self.exchange.finalizes() {
            return None;
        }
        if self.exchange != Exchange::Interrupted {
            let agent = &report.outcome.as_ref().unwrap().agents[0];
            self.saved(agent);
            stats.saved_for_judge += 1;
        }
        Some(self.draft)
    }

    fn check_reply(self, report: &Simulation, stats: &mut Stats) {
        match self.exchange {
            Exchange::Concurrent => {
                let counted = incident::concurrent(report, self.size, self.pause());
                stats.input_tokens += counted.input;
                stats.output_tokens += counted.output;
                return;
            }
            Exchange::ConnectTimeout => return incident::connection_timeout(report),
            Exchange::Unauthorized => return incident::UNAUTHORIZED.check(report, None),
            Exchange::InvalidKey => return incident::INVALID_KEY.check(report, None),
            _ => {}
        }
        let forwarded = json!({"kind":"forwarded"});
        let cut = |reason: Cut| json!({"kind":"cut","reason":reason});
        let idle = Cut::IdleRead {
            seconds: NonZeroU32::new(300).unwrap(),
        };
        let expected = match self.exchange {
            Exchange::IdleRetry => vec![cut(idle), forwarded],
            Exchange::Buffered => vec![cut(idle)],
            Exchange::Exit | Exchange::ExtraData | Exchange::Interrupted => {
                vec![cut(Cut::Cancelled)]
            }
            Exchange::Deadline => vec![cut(Cut::Deadline)],
            _ => vec![forwarded],
        };
        let counted = incident::answers(report, &expected);
        stats.input_tokens += counted.input;
        stats.output_tokens += counted.output;
        self.timing(report, &counted);
        match self.exchange {
            Exchange::IdleRetry => incident::delivered(report, &[true, false], self.size),
            Exchange::Buffered => incident::delivered(report, &[true], self.size),
            Exchange::Short | Exchange::Quiet | Exchange::Blocked => {
                incident::delivered(report, &[false], self.size);
            }
            _ => assert_eq!(
                report.files[Path::new("model/0.response")],
                incident::THOUGHT.as_bytes()
            ),
        }
    }

    fn timing(self, report: &Simulation, counted: &incident::Accounting) {
        let began = report
            .trace
            .iter()
            .find_map(|(at, event)| {
                matches!(event, Observation::UpstreamOpen { id: 0, .. }).then_some(*at)
            })
            .unwrap();
        let first = counted.ended[0].checked_sub(began).unwrap().as_secs();
        if matches!(self.exchange, Exchange::Blocked | Exchange::Buffered) {
            let closed = report
                .trace
                .iter()
                .find_map(|(at, event)| {
                    matches!(event, Observation::UpstreamClose(0)).then_some(*at)
                })
                .unwrap();
            assert_eq!(closed.checked_sub(began).unwrap().as_secs(), first);
        }
        match self.exchange {
            Exchange::Quiet => assert!(counted.quiet > Duration::from_secs(300)),
            Exchange::IdleRetry | Exchange::Buffered => {
                let last = report
                    .trace
                    .iter()
                    .rev()
                    .find_map(|(at, event)| {
                        matches!(event,Observation::UpstreamRead(0,n) if *n>0).then_some(*at)
                    })
                    .unwrap();
                assert_eq!(counted.ended[0].checked_sub(last).unwrap().as_secs(), 300);
            }
            Exchange::Blocked => assert_eq!(first, 604),
            Exchange::Short => assert!(first < 1),
            _ => assert!(first < 305),
        }
    }

    fn saved(self, agent: &AgentOutcome) {
        assert!(!agent.output.as_ref().unwrap().finalized);
        match self.exchange {
            Exchange::Deadline => assert_eq!(agent.work_end, WorkEnd::Deadline),
            Exchange::ConnectTimeout
            | Exchange::Buffered
            | Exchange::Exit
            | Exchange::Unauthorized
            | Exchange::InvalidKey => {
                assert_eq!(agent.work_end, WorkEnd::AgentExited(ExitStatus::Code(1)));
            }
            Exchange::ExtraData => assert!(matches!(agent.work_end, WorkEnd::AgentFailed(_))),
            _ => unreachable!("a completed model request finalizes the output"),
        }
        if self.exchange == Exchange::Buffered {
            assert!(
                agent
                    .route_failure
                    .as_ref()
                    .is_some_and(|why| why.contains("idle for 300 s"))
            );
        } else if self.exchange == Exchange::ConnectTimeout {
            assert!(
                agent
                    .route_failure
                    .as_ref()
                    .is_some_and(|why| why.contains("504"))
            );
        } else if !matches!(self.exchange, Exchange::Unauthorized | Exchange::InvalidKey) {
            assert_eq!(agent.route_failure, None);
        }
    }
}
