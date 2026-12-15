//! Replay a contiguous range of local workflow simulations. Each JSON line covers up to
//! 1,000 checked seeds. To replay one case, pass its seed and `--count 1`.

#![expect(
    clippy::unwrap_used,
    reason = "a broken fixture or violated invariant fails the campaign at the current seed"
)]

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::time::Duration;

use clap::Parser;
use daemon::Scenario;
use decision::{AgentOutput, Event, LeaseId, PayloadRef, WorkEnd};
use lang::Args;
use runtime::{
    Observation, Simulation, SimulationFault as Fault, SimulationScript, Stopped, task as bodies,
};
use schema::frame::MAX_BODY_BYTES;
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::op::TransferEnd;
use schema::workflow::Workflow;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stdx::reactor::Interest;
use task::{Profile, ROLES, Workload};
mod builder;
mod cloud;
mod copy;
mod daemon;
mod faults;
mod incident;
mod model;
mod output;
mod record;
mod registry;
mod task;
mod trace;

#[derive(Parser)]
#[command(about = "Check local workflow simulations and write JSON Lines")]
struct Options {
    /// First seed, inclusive.
    #[arg(long)]
    seed: u64,
    /// Number of consecutive seeds.
    #[arg(long)]
    count: NonZeroU64,
}

fn main() -> Result<(), String> {
    let Options { seed, count } = Options::parse();
    let last = seed
        .checked_add(count.get() - 1)
        .ok_or("the seed range overflows u64")?;
    thread_local! { static CURRENT: Cell<u64> = const { Cell::new(0) }; }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |failure| {
        hook(failure);
        let seed = CURRENT.get();
        let _ = writeln!(
            io::stderr(),
            "replay --seed {seed} --count 1\n{:?}",
            Case::new(seed)
        );
    }));
    let mut batch = Batch::default();
    let mut output = io::stdout().lock();
    for seed in seed..=last {
        CURRENT.set(seed);
        Case::new(seed).run(seed, &mut batch);
        batch.count += 1;
        if batch.count == 1_000 || seed == last {
            batch.seed = seed - (batch.count - 1);
            Sha256Digest::from(<[u8; 32]>::from(batch.digest.finalize_reset()))
                .hex()
                .clone_into(&mut batch.trace_sha256);
            writeln!(output, "{}", json!(batch)).map_err(|why| why.to_string())?;
            batch = Batch::default();
        }
    }
    Ok(())
}

#[derive(Default, Serialize)]
struct Batch {
    seed: u64,
    count: u64,
    overlapping_pairs: u64,
    built_during_execution: u64,
    builder_retries: u64,
    images_built: u64,
    config_uploads: u64,
    build_cache_hits: u64,
    contended_locks: u64,
    models: model::Stats,
    copies: copy::Stats,
    outputs: output::Stats,
    asset_runs: u64,
    ec2_asset_retries: u64,
    shared_jobs: u64,
    busy_retries: u64,
    runner_leases: u64,
    timed_out_commands: u64,
    companion_sessions: u64,
    transferred_bytes: u64,
    routed_runner_runs: u64,
    judged: u64,
    stopped: u64,
    cleanup_failed: u64,
    restarts: u64,
    recovered: BTreeMap<String, u64>,
    interrupted_reaps: BTreeMap<String, u64>,
    final_delete_failed: u64,
    delayed_container: u64,
    retried_deletions: u64,
    retained: u64,
    accepted: u64,
    refused: u64,
    missing_workspace: u64,
    finalized: u64,
    unread_final_replies: u64,
    wrong_answers: u64,
    events: u64,
    blocked_reads: u64,
    blocked_writes: u64,
    distinct_outputs: u64,
    duplicate_outputs: u64,
    mixed_scores: u64,
    mixed_limits: u64,
    workloads: BTreeMap<Profile, u64>,
    selected_by_workload: BTreeMap<Profile, u64>,
    payloads: BTreeMap<&'static str, u64>,
    widths: BTreeMap<usize, u64>,
    chunks: BTreeMap<usize, u64>,
    faults: BTreeMap<String, u64>,
    injected: BTreeMap<String, u64>,
    combined: u64,
    reached: BTreeMap<String, u64>,
    faulted_agents: BTreeMap<usize, u64>,
    trace_sha256: String,
    #[serde(skip)]
    digest: Sha256,
}

#[derive(Clone, Copy, Debug)]
struct Answer {
    length: usize,
    vertices: u8,
}

impl Answer {
    fn draw(workload: Workload, b: &[u8]) -> Vec<Self> {
        (0..workload.agents)
            .map(|index| {
                let slot = if b[18] < 24 { 0 } else { index };
                let length = match workload.profile {
                    Profile::Hello => 6,
                    Profile::FrontierCs => 51_200,
                    Profile::Boundary => boundary(workload.limit, b[19 + slot], b[22 + slot]),
                };
                let vertices = if workload.agents == 1 {
                    b[16] & 15
                } else {
                    [0b1010, 0b0100, 0b0110][(usize::from(b[16]) + slot) % 3]
                };
                Self { length, vertices }
            })
            .collect()
    }

    fn bytes(self) -> Vec<u8> {
        let mut value = format!("{:04b}\n", self.vertices);
        if self.length >= 20 {
            value.push_str("# \"💡\"\\\r\n");
        }
        let mut bytes = value.into_bytes();
        bytes.resize(self.length, b'x');
        bytes
    }

    fn check(self, report: &Simulation, name: &Name, ordinal: usize, case: &Case) -> PayloadRef {
        let judge = case.judge();
        let bytes = self.bytes();
        let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&bytes)));
        let put = Path::new("/workspace").join(name.as_str());
        let got = format!("jobs/{}/got/{ordinal}/{name}", judge.job);
        assert!(
            report.payloads[&digest].as_ref() == bytes,
            "stored bytes for {name}"
        );
        assert!(
            report.sandboxes[&judge.slot].get(&put) == Some(&bytes),
            "judge input for {name}"
        );
        let expected = (!case.rejects_companion()).then_some(&bytes);
        assert_eq!(
            report.files.get(Path::new(&got)),
            expected,
            "collected bytes for {name}"
        );
        PayloadRef {
            size: bytes.len() as u64,
            digest,
        }
    }

    fn score(self) -> u32 {
        if self.length == 0 || self.vertices & (self.vertices << 1) != 0 {
            0
        } else {
            self.vertices.count_ones()
        }
    }

    fn size_class(self, limit: usize) -> &'static str {
        match self.length {
            0 => "empty",
            n if n > MAX_BODY_BYTES => "multiple_frames",
            n if n > limit => "over_limit",
            n if n == limit => "at_limit",
            _ => "under_limit",
        }
    }
}

#[derive(Clone, Copy)]
struct Judge {
    slot: u64,
    job: u64,
}

#[derive(Clone, Debug)]
struct Case {
    driver_seed: u64,
    workload: Workload,
    platform: Platform,
    fault: Option<Fault>,
    model: Option<model::Model>,
    runners: usize,
    asset: bool,
    answers: Vec<Answer>,
}

#[derive(Clone, Copy, Debug)]
enum Platform {
    Containerd(Scenario, NonZeroUsize),
    Cloud(cloud::Cloud),
}

struct Checked {
    report: Simulation,
    failed: Option<usize>,
    injected: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Replies {
    stored: usize,
    accepted: usize,
    refused: usize,
}

impl Platform {
    fn daemon(scenario: Scenario, draw: u8) -> Self {
        let chunk = match draw {
            0..=3 => 1,
            4..=19 => 7,
            20..=63 => 17,
            64..=127 => 127,
            128..=191 => 1024,
            _ => 65_536,
        };
        Self::Containerd(scenario, NonZeroUsize::new(chunk).unwrap())
    }
}

fn crashes(fault: Fault) -> bool {
    matches!(
        fault,
        Fault::CrashAfterReply
            | Fault::LoseLinkedVerdict
            | Fault::CrashAfterVerdict
            | Fault::CrashAfterDispatch(_)
            | Fault::CrashAfterFailedRepair
            | Fault::CrashAfterTornAllocation
            | Fault::CrashAfterCheckpoint
    )
}

fn after_receipt(fault: Fault) -> bool {
    matches!(
        fault,
        Fault::Publish
            | Fault::CrashAfterReply
            | Fault::LoseLinkedVerdict
            | Fault::InterruptTransfer
    )
}

impl Case {
    fn assigned(&self) -> bool {
        match self.platform {
            Platform::Cloud(cloud) => {
                !matches!(
                    self.fault,
                    Some(Fault::FailSpawn | Fault::FailWithdrawalSync)
                ) && cloud.assigned()
            }
            Platform::Containerd(scenario, _) => scenario.assigned(),
        }
    }

    fn new(seed: u64) -> Self {
        let b = Sha256::digest(seed.to_le_bytes());
        let mut workload = Workload::draw(&b);
        let answers = Answer::draw(workload, &b);
        let (scenario, fault) = Self::faults(&b, workload, answers[0].length);
        // A crash triggered by the local read needs the caller to survive
        // long enough to finish a partial write.
        if fault == Some(Fault::CrashAfterReply) {
            workload.grace = workload.grace.max(1);
        }
        let model = model::Model::draw(&b, workload, answers[0].length, scenario, fault);
        let runners = if fault == Some(Fault::InterruptTransfer) {
            1
        } else if matches!(scenario, Scenario::Clean | Scenario::FinalDelete)
            && matches!(fault, None | Some(Fault::Publish))
            && (model.is_some() || b[30] < 48)
        {
            selected(workload, &answers).count()
        } else {
            0
        };
        let assets = b[10] < 128;
        let cloud = match (scenario, fault) {
            (_, Some(Fault::InterruptStalled(_))) => Some(cloud::Cloud::staggered()),
            (Scenario::Clean, Some(fault))
                if crashes(fault)
                    || matches!(
                        fault,
                        Fault::FailAllocationWrite
                            | Fault::FailSpawn
                            | Fault::FailWithdrawalSync
                            | Fault::InterruptAfter(_)
                    ) =>
            {
                cloud::Cloud::recovery(b[31])
            }
            (Scenario::Clean, None) => {
                cloud::Cloud::draw(b[31], b[15], workload, model.is_some(), runners, assets)
            }
            _ => None,
        };
        let mut case = Self {
            driver_seed: u64::from_le_bytes(b[..8].try_into().unwrap()),
            workload,
            platform: cloud.map_or_else(|| Platform::daemon(scenario, b[15]), Platform::Cloud),
            fault: fault.or_else(|| model.and_then(model::Model::fault)),
            model,
            runners,
            asset: assets && cloud.is_some_and(cloud::Cloud::simulates_assets),
            answers,
        };
        if case.simple() && workload.agents == 1 && !case.shared() && b[10] < 64 {
            case.asset = true;
            if b[11] < 128 {
                case.fault = Some(Fault::InterruptAsset);
            }
        }
        case
    }

    fn simple(&self) -> bool {
        matches!(self.platform, Platform::Containerd(Scenario::Clean, _))
            && self.fault.is_none()
            && self.model.is_none()
            && self.runners == 0
            && !self.workload.missing_workspace
    }

    fn shared(&self) -> bool {
        self.simple()
            && self.workload.agents <= 2
            && self.answers[0].length <= self.workload.limit.min(4096)
    }

    fn work_target(&self) -> bool {
        self.shared() || matches!(self.fault, Some(Fault::InterruptStalled(_)))
    }

    fn judge(&self) -> Judge {
        let shared = u64::from(self.work_target());
        Judge {
            slot: self.workload.agents as u64 + shared,
            job: 2 * shared,
        }
    }

    fn relayed(&self) -> bool {
        self.runners > 0 && matches!(self.platform, Platform::Cloud(cloud) if cloud.companions())
    }

    fn rejects_companion(&self) -> bool {
        matches!(self.platform, Platform::Cloud(cloud) if cloud.rejects_companion())
    }

    fn timed(&self) -> bool {
        self.runners == 1
            && self.workload.agents == 1
            && self.fault.is_none()
            && self.model.is_none()
            && matches!(self.platform, Platform::Containerd(Scenario::Clean, _))
    }

    fn runner_ids(&self) -> impl Iterator<Item = u64> {
        let width = if self.relayed() { 3 } else { 1 };
        let first = self.judge().slot + 1;
        (0..self.runners as u64).map(move |n| first + n * width)
    }

    fn arguments(&self) -> Args {
        let options = [
            self.model.is_some().then_some("routed=true"),
            (self.runners > 0).then_some("leased=true"),
            self.relayed().then_some("relayed=true"),
            self.timed().then_some("timed=true"),
            self.work_target().then_some("shared=true"),
            self.asset.then_some("asset=true"),
        ];
        Args::parse(options.into_iter().flatten()).unwrap()
    }

    fn run(&self, seed: u64, batch: &mut Batch) {
        let args = self.arguments();
        let offer = match self.platform {
            Platform::Containerd(..) => task::Offer::local(),
            Platform::Cloud(cloud) => cloud.offer(),
        };
        let task = self
            .workload
            .prepare(seed, &args, offer, |builds, sources, peer| {
                daemon::overlap(self, builds, sources, [peer, &args], batch);
            });
        let started = batch.built(seed, &task);
        let bodies = bodies::Bodies::new(&task.sources, &args).unwrap();
        let Checked {
            report,
            failed,
            injected,
        } = match self.platform {
            Platform::Containerd(scenario, chunk) => {
                *batch.chunks.entry(chunk.get()).or_default() += 1;
                let provider = scenario.model(
                    self.workload.agents + self.runners + usize::from(self.shared()),
                    chunk,
                );
                let injected = provider.daemon.fault.get().is_some();
                let report = self.simulate(&task, &bodies, &provider);
                let failed = scenario.check(&provider, self, &report, batch);
                Checked {
                    report,
                    failed,
                    injected,
                }
            }
            Platform::Cloud(cloud) => cloud.run(self, &task, &bodies, batch),
        };
        *batch.workloads.entry(self.workload.profile).or_default() += 1;
        *batch.widths.entry(self.workload.agents).or_default() += 1;
        self.check_faults(&task, injected, &report, batch);
        if self.asset && report.outcome.is_ok() {
            record::asset(&report, true);
        }
        batch.asset_runs += u64::from(self.asset);
        let replies = self.replies(&report.replies);
        batch.accepted += replies.accepted as u64;
        batch.refused += replies.refused as u64;
        if report.outcome.is_ok() {
            let checked = self.verify(&report, task.placed.workflow(), failed, batch);
            let unread = record::final_replies(&report, self.workload, checked.locked);
            assert_eq!(replies.accepted + unread, checked.replies.accepted);
            assert_eq!(replies.refused, checked.replies.refused);
            assert_eq!(replies.stored, checked.replies.stored);
            batch.unread_final_replies += unread as u64;
            batch.judged += 1;
        } else {
            let unread = if self.workload.grace == 0 && self.fault.is_some_and(after_receipt) {
                record::stopped_final(&report, self.workload)
            } else {
                0
            };
            self.stopped(&report, &replies, unread);
            batch.unread_final_replies += unread as u64;
            batch.stopped += 1;
        }
        batch.trace(&report, started, decision::lasts(&task.placed), self);
        copy::check(seed, report, batch);
    }

    fn stopped(&self, report: &Simulation, replies: &Replies, unread: usize) {
        let saved: Value =
            serde_json::from_slice(&report.files[Path::new("outcome.json")]).unwrap();
        let expected = match (self.fault, report.outcome.as_ref().unwrap_err()) {
            (Some(fault), _) if crashes(fault) => {
                json!({"state": "failed", "reason": "its driver ended without an outcome"})
            }
            (_, Stopped::Failed(reason)) => json!({"state": "failed", "reason": reason}),
            (_, Stopped::Interrupted(signal)) => json!({"state": "interrupted", "signal": signal}),
        };
        assert_eq!(saved, expected);
        assert_eq!(report.cleanup_error, None);
        self.check_prefix(report, replies);
        if let Some(fault) = self.fault {
            assert_eq!(replies.stored, usize::from(self.model.is_some()));
            assert_eq!(replies.accepted + unread, usize::from(after_receipt(fault)));
            assert_eq!(replies.refused, 0);
            if matches!(
                fault,
                Fault::InterruptAsset
                    | Fault::InterruptAfter(_)
                    | Fault::InterruptStalled(_)
                    | Fault::CrashAfterDispatch(_)
                    | Fault::CrashAfterFailedRepair
                    | Fault::CrashAfterTornAllocation
                    | Fault::CrashAfterCheckpoint
                    | Fault::FailWithdrawalSync
            ) {
                assert!(report.payloads.is_empty());
                return;
            }
            assert_eq!(report.payloads.len(), 1);
            assert_eq!(
                report.payloads.values().next().unwrap().as_ref(),
                self.answers[0].bytes()
            );
        }
    }

    fn simulate(
        &self,
        task: &task::Task,
        bodies: &runtime::task::Bodies<'_>,
        provider: &impl provider::Simulated,
    ) -> Simulation {
        let calls = (0..self.workload.agents)
            .map(|i| {
                self.history(i)
                    .into_iter()
                    .map(output::Call::request)
                    .collect()
            })
            .collect();
        if let Some(model) = self.model {
            model
                .script()
                .run(&task.placed, bodies, provider, self.schedule(), calls)
        } else {
            let script = if self.shared() {
                SimulationScript::Jobs {
                    grants: vec![Name::from_static("post"), Name::from_static("recall")],
                    wait: Duration::from_secs(60),
                }
            } else if self.race() {
                SimulationScript::Race
            } else {
                SimulationScript::Direct
            };
            runtime::simulate(
                &task.placed,
                bodies,
                provider,
                self.schedule(),
                calls,
                script,
            )
            .unwrap()
        }
    }

    fn check_faults(
        &self,
        task: &task::Task,
        provider_fault: bool,
        report: &Simulation,
        batch: &mut Batch,
    ) {
        let reached = report.trace.iter().filter_map(|(_, event)| match event {
            Observation::Injected(fault) => Some(*fault),
            _ => None,
        });
        assert!(reached.eq(self.fault));
        if let Some(fault) = self.fault {
            *batch.injected.entry(format!("{fault:?}")).or_default() += 1;
            batch.combined += u64::from(provider_fault);
            if crashes(fault) {
                self.check_recovery(report, fault, batch);
            }
        }
        if let Some(Fault::DelayAdmission(delay)) = self.fault {
            let reached = |expected| report.trace.iter().any(|(_, event)| *event == expected);
            assert!(reached(Observation::Inspect(0)));
            assert_eq!(reached(Observation::Console(0)), delay == Duration::MAX);
            assert_eq!(reached(Observation::Accept(0)), delay != Duration::MAX);
        }
        if self.shared() {
            record::shared(report, self.judge(), &self.answers[0].bytes(), batch);
        }
        if let Some(model) = self.model {
            model.check(&task.builds, report, provider_fault, &mut batch.models);
        }
        if let Some(
            fault @ (Fault::InterruptAppend | Fault::InterruptModel | Fault::InterruptTransfer),
        ) = self.fault
        {
            self.interrupted(report, fault);
        } else if self.rejects_companion() {
            let mut leases = report
                .events
                .iter()
                .filter_map(|(_, event, _)| match event {
                    Event::LeaseFailed { .. }
                    | Event::LeaseReady { .. }
                    | Event::LeaseEnded { .. } => Some(event),
                    _ => None,
                });
            assert!(
                matches!(leases.next(), Some(Event::LeaseFailed { lease: LeaseId(0), reason }) if reason.contains("last companion rejected admission"))
            );
            assert!(leases.next().is_none());
        } else if self.runners > 0 {
            self.check_runners(report, batch);
        }
    }

    fn interrupted(&self, report: &Simulation, fault: Fault) {
        use Observation::{Appended, Close, Deleted, Injected, UpstreamClose};

        assert!(
            matches!(report.outcome, Err(Stopped::Interrupted(_))),
            "{:?}",
            report.outcome
        );
        assert!(report.live.is_empty());
        assert_eq!(report.durable, report.files[Path::new("log.jsonl")].len());
        let mut trace = report.trace.iter().map(|(_, event)| event);
        assert!(trace.any(|event| *event == Injected(fault)));
        match fault {
            Fault::InterruptAppend => {
                assert_eq!(report.replies, []);
                assert!(trace.any(|event| *event == Appended));
            }
            Fault::InterruptModel => assert!(trace.any(|event| *event == UpstreamClose(0))),
            Fault::InterruptTransfer => {
                use schema::frame;
                use schema::sandbox::{HelloReply, ToSandbox};

                assert_eq!(
                    report.sandboxes[&2][Path::new("/work/input/solver")],
                    self.answers[0].bytes()
                );
                assert!(
                    !report.sandboxes[&1]
                        .contains_key(Path::new("/workspace/returned-solver/solver"))
                );
                assert!(
                    report
                        .files
                        .keys()
                        .all(|path| !path.starts_with("leases/0/transfer"))
                );
                let mut wire = Vec::new();
                for (_, event) in &report.trace {
                    if let Observation::Write(2, bytes) = event {
                        wire.extend_from_slice(bytes);
                    }
                }
                let mut input = wire.as_slice();
                assert_eq!(
                    frame::read::<HelloReply>(&mut input).unwrap().unwrap().0,
                    HelloReply::Accepted
                );
                let mut commands =
                    std::iter::from_fn(|| frame::read::<ToSandbox>(&mut input).unwrap());
                assert!(commands.any(|(message, _)| matches!(message, ToSandbox::Freeze { .. })));
                assert!(matches!(
                    commands.next(),
                    Some((ToSandbox::Collect { .. }, _))
                ));
                assert!(trace.any(|event| *event == Close(2)));
                assert!(trace.any(|event| *event == Deleted(2)));
            }
            _ => unreachable!("only forced interrupts stop this case"),
        }
    }

    fn check_runners(&self, report: &Simulation, batch: &mut Batch) {
        let judge = self.judge().slot;
        let mut expected = Vec::new();
        let mut runners = self.runner_ids();
        for (number, (role, answer)) in selected(self.workload, &self.answers).enumerate() {
            let lease = LeaseId(number as u64);
            let runner = runners.next().unwrap();
            let bytes = answer.bytes();
            let input = format!("/work/input/{role}");
            let returned = format!("/workspace/returned-{role}/{role}");
            let last = if self.relayed() {
                let via = format!("/work/via/{role}");
                let first = &report.sandboxes[&(runner + 1)];
                let second = &report.sandboxes[&(runner + 2)];
                assert_eq!(first.get(Path::new(&via)), Some(&bytes));
                assert!(!first.contains_key(Path::new(&input)));
                assert!(!second.contains_key(Path::new(&via)));
                assert!(report.sandboxes[&runner].is_empty());
                closed_together(report, runner);
                batch.companion_sessions += 2;
                runner + 2
            } else {
                runner
            };
            assert!(
                report.sandboxes[&last].get(Path::new(&input)) == Some(&bytes),
                "{input}: {:?}",
                report.outcome
            );
            assert!(
                report.sandboxes[&judge].get(Path::new(&returned)) == Some(&bytes),
                "{returned}: {:?}",
                report.outcome
            );
            expected.push(Event::LeaseReady { lease });
            if self.timed() {
                expected.push(record::timed_out(report, lease, runner));
                batch.timed_out_commands += 1;
            }
            for transfer in 0..if self.relayed() { 4 } else { 2 } {
                expected.push(Event::TransferEnded {
                    lease,
                    transfer: transfer + u64::from(self.timed()),
                    end: TransferEnd::Moved {
                        entries: 1,
                        bytes: bytes.len() as u64,
                    },
                });
                batch.transferred_bytes += bytes.len() as u64;
            }
            expected.push(Event::LeaseEnded { lease });
            let staging = format!("leases/{number}/transfer");
            assert!(report.files.keys().all(|path| !path.starts_with(&staging)));
            batch.runner_leases += 1;
        }
        let seen = report
            .events
            .iter()
            .filter_map(|(_, event, _)| match event {
                Event::LeaseReady { .. }
                | Event::CommandEnded { .. }
                | Event::TransferEnded { .. }
                | Event::LeaseEnded { .. }
                | Event::LeaseFailed { .. } => Some(event),
                _ => None,
            });
        assert!(seen.eq(&expected), "runner events differ from {expected:?}");
        let deleted = report.deleted.iter().copied().filter(|id| *id > judge);
        assert!(deleted.eq(self.runner_ids()));
        batch.routed_runner_runs += u64::from(self.model.is_some());
    }

    fn submitted(&self, i: usize, failed: Option<usize>, end: &WorkEnd, batch: &mut Batch) -> bool {
        if self.fault == Some(Fault::DelayAdmission(Duration::MAX)) {
            assert!(matches!(end, WorkEnd::AgentFailed(_)), "{end:?}");
        } else if self.fault == Some(Fault::StallOutput) {
            assert_eq!(*end, WorkEnd::Deadline);
            return true;
        } else if self.fault == Some(Fault::TruncateOutput) {
            assert!(matches!(end, WorkEnd::AgentFailed(why) if why.contains("in a frame")));
            return true;
        } else if self.fault == Some(Fault::IncompatibleHello) {
            assert!(matches!(end, WorkEnd::AgentFailed(why) if why.contains("protocol")));
        } else if self.fault == Some(Fault::EarlyOutput) {
            assert!(
                matches!(end, WorkEnd::AgentFailed(why) if why.contains("takes no ops")),
                "{end:?}"
            );
        } else if Some(i) == failed {
            assert!(matches!(*end, WorkEnd::AgentFailed(_)));
        } else if self.workload.missing_workspace && i + 1 == self.workload.agents {
            assert!(
                matches!(end, WorkEnd::AgentFailed(why) if why.contains("workspace/.codex")),
                "{end:?}"
            );
            batch.missing_workspace += 1;
        } else {
            return true;
        }
        false
    }

    fn verify(
        &self,
        report: &Simulation,
        workflow: &Workflow,
        failed: Option<usize>,
        batch: &mut Batch,
    ) -> output::Checked {
        let work = self.workload;
        let outcome = report.outcome.as_ref().unwrap();
        let judge = self.judge();
        assert_eq!(outcome.agents.len(), work.agents);
        let mut checked = output::Checked::default();
        let mut over_limit = false;
        let mut payloads = BTreeSet::new();
        let mut verdict = Vec::new();
        let mut scores = BTreeSet::new();
        let mut selected = 0;
        for (i, (agent, actual)) in workflow.agents().zip(&outcome.agents).enumerate() {
            assert_eq!(actual.agent, agent.id);
            if i != 0 || self.model.is_none_or(model::Model::finalized) {
                assert_eq!(actual.route_failure, None);
            }
            let name = Name::from_static(ROLES[i]);
            let mut score = None;
            if self.submitted(i, failed, &actual.work_end, batch) {
                over_limit |= self.answers[i].length > work.limit;
                let expected = checked.agent(self, report, i, &actual.work_end, batch);
                if expected.locked && work.grace == 0 {
                    batch.finalized += 1;
                }
                if let Some(answer) = expected.selected {
                    selected += 1;
                    let payload = answer.check(report, &name, selected, self);
                    payloads.insert(payload.digest.clone());
                    assert_eq!(
                        actual.output,
                        Some(AgentOutput {
                            payload,
                            finalized: expected.locked
                        })
                    );
                    let points = answer.score();
                    score = Some(points);
                    scores.insert(points);
                    batch.wrong_answers += u64::from(points == 0);
                }
            }
            assert_eq!(actual.output.is_some(), score.is_some());
            verdict.push((name, json!(score)));
        }
        assert!(report.payloads.keys().eq(&checked.stored));
        if self.rejects_companion() {
            assert!(matches!(&outcome.result, Err(decision::Failure::Error(_))));
        } else {
            assert_eq!(outcome.result.as_ref().unwrap().values(), verdict);
        }
        *batch.selected_by_workload.entry(work.profile).or_default() += selected as u64;
        batch.distinct_outputs += u64::from(payloads.len() > 1);
        batch.duplicate_outputs += u64::from(selected > payloads.len());
        batch.mixed_scores += u64::from(scores.len() > 1);
        batch.mixed_limits += u64::from(selected > 0 && over_limit);
        let missing = failed.filter(|_| !self.assigned());
        record::lifecycle(report, judge.slot, self.runner_ids(), missing, self.fault);
        checked
    }
}

fn closed_together(report: &Simulation, main: u64) {
    let members = main..=main + 2;
    let end = report
        .trace
        .iter()
        .position(|(_, event)| *event == Observation::Delete(main))
        .unwrap();
    let mut closed: Vec<_> = report.trace[..end]
        .iter()
        .filter_map(|(_, event)| match event {
            Observation::Close(id) if members.contains(id) => Some(*id),
            _ => None,
        })
        .collect();
    closed.sort_unstable();
    assert!(closed.into_iter().eq(members));
}

// Runner cases begin judging with every agent that had a workspace.
fn selected(work: Workload, answers: &[Answer]) -> impl Iterator<Item = (&'static str, Answer)> {
    ROLES
        .into_iter()
        .zip(answers.iter().copied())
        .take(work.agents - usize::from(work.missing_workspace))
        .filter(move |(_, answer)| answer.length <= work.limit)
}

fn boundary(limit: usize, size: u8, draw: u8) -> usize {
    match size {
        0 if draw < 16 => MAX_BODY_BYTES + 1,
        0..=9 => 0,
        10..=49 => limit + 1,
        50..=99 => limit,
        100..=139 => limit - 1,
        _ => 4 + usize::from(draw) % (limit - 3),
    }
}

impl Batch {
    fn built(&mut self, seed: u64, task: &task::Task) -> Duration {
        self.record("case", (seed, &task.builds, task.placed.workflow().ir()));
        for observation in &task.builds {
            match observation.event {
                builder::Event::Uploaded => self.config_uploads += 1,
                builder::Event::Lost => self.builder_retries += 1,
                builder::Event::Published => self.images_built += 1,
                builder::Event::Cached => self.build_cache_hits += 1,
                builder::Event::Contended => self.contended_locks += 1,
                _ => {}
            }
        }
        task.builds.last().unwrap().at
    }

    fn trace(&mut self, report: &Simulation, started: Duration, by: Duration, case: &Case) {
        let fault = case.fault;
        let judge = case.judge();
        let log = match case.platform {
            Platform::Cloud(cloud) if cloud.registry_failure() => &[][..],
            _ => record::log(report, fault),
        };
        assert!(report.events.is_sorted_by_key(|e| e.0));
        self.events += report.events.len() as u64;
        let mut elapsed = Duration::ZERO;
        let mut written = Vec::new();
        let mut pending = None;
        let mut durable = 0;
        let mut published = false;
        self.record("observations", report.trace.len());
        for (at, observation) in &report.trace {
            assert!(*at >= elapsed && *at <= by);
            elapsed = *at;
            // The execution clock starts at zero after the build.
            self.hash(started + *at, observation);
            match observation {
                Observation::Append { line, durable } => {
                    assert!(pending.replace((*durable, line)).is_none());
                }

                Observation::Blocked(_, interest) => {
                    self.blocked_reads += u64::from(*interest == Interest::Read);
                    self.blocked_writes += u64::from(*interest == Interest::Write);
                }
                Observation::Appended | Observation::SyncFailed { .. } => {
                    let (sync, line) = pending.take().unwrap();
                    written.extend_from_slice(line);
                    if let Observation::SyncFailed { durable: before } = observation {
                        assert!(sync && fault == Some(Fault::Sync));
                        assert_eq!(*before, durable);
                    } else if sync {
                        durable = written.len();
                    }
                }
                Observation::Synced => durable = written.len(),
                // Recovery discards completed but unsynced writes such as an asset receipt.
                Observation::Recovered { .. } => written.truncate(durable),
                Observation::Published => {
                    assert!(!published && pending.is_none() && durable == written.len());
                    record::publication(report, &log[..durable], judge.job);
                    published = true;
                }
                Observation::Close(id) | Observation::Delete(id) | Observation::Deleted(id) => {
                    if *id == judge.slot
                        && matches!(
                            fault,
                            Some(
                                Fault::Publish
                                    | Fault::LoseLinkedVerdict
                                    | Fault::InterruptTransfer
                            )
                        )
                    {
                        assert!(matches!(observation, Observation::Deleted(_)) && !published);
                    } else {
                        assert_eq!(*id == judge.slot, published);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(published, report.outcome.is_ok());
        assert_eq!(durable, report.durable);
        if pending.is_some() {
            assert!(report.outcome.is_err());
            assert_ne!(fault, Some(Fault::Sync));
        }
        assert_eq!(log, written);
        self.finish_trace(report);
    }
}
