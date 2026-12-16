//! Replay a contiguous range of local workflow simulations. Each JSON line covers up to
//! 1,000 checked seeds. To replay one case, pass its seed and `--count 1`.

#![expect(
    clippy::unwrap_used,
    reason = "a broken fixture or violated invariant fails the campaign at the current seed"
)]

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use daemon::Scenario;
use decision::{PayloadRef, WorkEnd};
use lang::Args;
use runtime::{Simulation, SimulationFault as Fault, SimulationScript, Stopped, task as bodies};
use schema::frame::MAX_BODY_BYTES;
use schema::ir::{Name, Sha256Digest};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shrink::{Choices, Draw};
use task::{Profile, ROLES, Workload};
mod builder;
mod check;
mod cloud;
mod copy;
mod daemon;
mod enumerate;
mod faults;
mod incident;
mod installation;
mod language;
mod model;
mod offers;
mod output;
mod quotas;
mod record;
mod registry;
mod shrink;
mod task;
mod topology;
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
    /// Exercise one workload family on every seed.
    #[arg(long)]
    only: Option<Suite>,
    /// Replay one case with hexadecimal generator bytes. Missing bytes are zero.
    #[arg(long, requires = "only")]
    choices: Option<Choices>,
    #[arg(long, hide = true, requires = "only")]
    #[arg(value_parser = |s: &str| Sha256Digest::try_from(s.to_owned()))]
    probe: Option<Sha256Digest>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Suite {
    Driver,
    Language,
    Offers,
    Topology,
    Quotas,
    Mixed,
    Hosted,
    Installation,
}

impl Suite {
    fn run(self, seed: u64, batch: &mut Batch, choices: Option<&[u8]>) {
        shrink::track(seed, self, || match self {
            Self::Driver => {
                let case = Case::new(seed, choices);
                let exchange = case.model.map(|m| m.exchange);
                // All-zero size draws can otherwise turn small replies into multi-frame ones.
                let split = case.answers.iter().any(|a| a.length > MAX_BODY_BYTES);
                let faults = (case.fault, case.schedule().reap, exchange, split);
                match case.platform {
                    Platform::Containerd(scenario, _) => shrink::context((scenario, faults)),
                    Platform::Cloud(cloud) => shrink::context((cloud, faults)),
                }
                case.run(seed, batch);
            }
            Self::Language => language::run(seed, batch, choices),
            Self::Offers => offers::run(seed, batch, choices),
            Self::Topology => topology::run(seed, batch, choices),
            Self::Quotas => quotas::run(seed, batch, choices),
            Self::Mixed => cloud::mixed::run(seed, batch),
            Self::Hosted => cloud::hosted::run(seed, batch),
            Self::Installation => installation::run(seed, batch, choices),
        });
    }
}

fn competition(seed: u64) -> builder::Competition {
    let competition = builder::Competition::draw(seed);
    shrink::context(competition.scenario);
    competition
}

fn workloads(seed: u64, options: &Options, batch: &mut Batch) {
    if let Some(suite) = options.only {
        let choices = options.choices.as_ref().map(|c| c.0.as_slice());
        suite.run(seed, batch, choices);
        return;
    }
    Suite::Driver.run(seed, batch, None);
    Suite::Language.run(seed, batch, None);
    match seed % 16 {
        0 => Suite::Mixed.run(seed, batch, None),
        1 | 9 => Suite::Offers.run(seed, batch, None),
        2 => Suite::Quotas.run(seed, batch, None),
        3 | 11 => Suite::Topology.run(seed, batch, None),
        8 => Suite::Hosted.run(seed, batch, None),
        _ => {}
    }
    // An installation runs several full workflows per seed.
    if seed % 64 == 5 {
        Suite::Installation.run(seed, batch, None);
    }
}

fn main() -> Result<(), String> {
    let options = Options::parse();
    let last = options
        .seed
        .checked_add(options.count.get() - 1)
        .ok_or("the seed range overflows u64")?;
    shrink::install(&options)?;
    let mut batch = Batch::default();
    let mut output = io::stdout().lock();
    for seed in options.seed..=last {
        workloads(seed, &options, &mut batch);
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
    mixed_providers: BTreeMap<String, u64>,
    overlapping_pairs: u64,
    built_during_execution: u64,
    builder_retries: u64,
    images_built: u64,
    config_uploads: u64,
    build_cache_hits: u64,
    contended_locks: u64,
    models: model::Stats,
    language: language::Stats,
    offers: offers::Stats,
    topology: topology::Stats,
    installation: installation::Stats,
    quotas: quotas::Stats,
    copies: copy::Stats,
    clients: copy::ClientStats,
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
    pending_launches: u64,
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

    fn prior(self) -> Self {
        Self {
            vertices: self.vertices ^ 15,
            length: 5,
        }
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

    fn new(seed: u64, choices: Option<&[u8]>) -> Self {
        let b = shrink::bytes(seed, choices);
        let mut workload = Workload::draw(&b);
        let answers = Answer::draw(workload, &b);
        let (scenario, fault) = Self::faults(&b, workload, answers[0].length);
        // A crash triggered by the local read needs the caller to survive
        // long enough to finish a partial write.
        if fault == Some(Fault::CrashAfterReply) {
            workload.grace = workload.grace.max(1);
        }
        let model = model::Model::draw(&b, workload, answers[0], scenario, fault);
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

    fn prepare(&self, seed: u64, args: &Args, batch: &mut Batch) -> task::Task {
        let competition = competition(seed);
        let offer = match self.platform {
            Platform::Containerd(..) => task::Offer::local(),
            Platform::Cloud(cloud) => cloud.offer().alone(),
        };
        self.workload
            .prepare(competition, args, offer, |builds, sources, peer| {
                daemon::overlap(self, builds, sources, [peer, args], batch);
            })
    }

    fn run(&self, seed: u64, batch: &mut Batch) {
        let args = self.arguments();
        let task = self.prepare(seed, &args, batch);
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
                let injected = provider.daemon.inventory().pending_fault().is_some();
                let report = self.simulate(&task, &bodies, &task::single(&provider));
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
        let draft = self.check_faults(&task, injected, &report, batch);
        if self.asset && report.outcome.is_ok() {
            record::asset(&report, true);
        }
        batch.asset_runs += u64::from(self.asset);
        let replies = self.replies(&report.replies);
        batch.accepted += replies.accepted as u64;
        batch.refused += replies.refused as u64;
        if report.outcome.is_ok() {
            let checked = self.verify(
                &report,
                task.placed.workflow(),
                failed,
                draft.is_some(),
                batch,
            );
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
        batch.check_primary(&report, decision::lasts(&task.placed), self);
        batch.trace(started, &report);
        copy::check(seed, report, batch);
    }

    fn stopped(&self, report: &Simulation, replies: &Replies, unread: usize) {
        let saved: Value =
            serde_json::from_slice(&report.files[Path::new("outcome.json")]).unwrap();
        let expected = match (self.fault, report.outcome.as_ref().unwrap_err()) {
            (Some(fault), _) if crashes(fault) => {
                let mut lost =
                    json!({"state": "failed", "reason": "its driver ended without an outcome"});
                if !record::released(report, &record::inventory(&report.files, "simulation")) {
                    lost["cleanup"] = json!("pending");
                }
                lost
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
                    | Fault::Payload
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
        providers: &provider::simulation::Providers<'_>,
    ) -> Simulation {
        let calls: Vec<Vec<_>> = (0..self.workload.agents)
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
                .run(&task.placed, bodies, providers, self.schedule(), calls)
        } else {
            let script = if self.shared() {
                let jobs = ["post", "recall"].map(|grant| runtime::SimulationCall {
                    grant: Name::from_static(grant),
                    arguments: BTreeMap::new(),
                    payload: calls[0][0].payload.clone(),
                });
                let work = runtime::AgentWork {
                    jobs: jobs.into(),
                    session: None,
                };
                SimulationScript::Work {
                    agents: BTreeMap::from([(Name::from_static("solver"), work)]),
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
                providers,
                self.schedule(),
                calls,
                script,
            )
            .unwrap()
        }
    }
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
