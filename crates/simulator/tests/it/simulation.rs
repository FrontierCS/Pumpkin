use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::time::Duration;

use containerd::simulation::{Daemon, Fault, Inventory, Rpc};
use containerd_provider::Simulated;
use decision::{Action, Event, WorkEnd};
use lang::{Args, Label, Loader};
use placement::{Offer, Placed};
use provider::{RunTag, Sweep};
use runtime::SimulationScript::Direct;
use runtime::{Observation, Simulation, SimulationCall, Stopped, simulate, task as bodies};
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::op::{CallReply, OpReply, OutputReply, Receipt};
use schema::workflow::{Class, Offers, Workflow};
use serde_json::json;
use sha2::{Digest, Sha256};
use stdx::process::{self, Bound, Echo, Environment, Run};
use stdx::reactor::Interest;
#[path = "../../src/builder.rs"]
mod builder;
mod failures;
mod installation;
mod model;
#[path = "../../src/registry.rs"]
mod registry;
#[path = "../../src/task.rs"]
mod task;
mod timeline;
mod transfer;

#[test]
fn overlapping_builds_share_locks_and_recover_after_a_driver_stops() {
    use registry::Fault::{Config, Manifest, Missing};

    let args = Args::parse([]).unwrap();
    for seed in 0..40u64 {
        let work = task::Workload::draw(&Sha256::digest(seed.to_le_bytes()));
        let mut paired = false;
        let one = work.prepare(
            builder::Competition::draw(seed),
            &args,
            task::Offer::local(),
            |builds, _, peer| {
                assert!(builds.running());
                let mut next = Some(builds.start());
                while let Some(now) = next {
                    next = builds.advance(now, |index, placed, _| {
                        if index == 0 {
                            paired = true;
                            worker::check(placed.workflow(), peer).unwrap();
                        }
                    });
                }
            },
        );
        let two = work.prepare(
            builder::Competition::draw(seed),
            &args,
            task::Offer::local(),
            |_, _, _| {},
        );
        let image = &one.placed.workflow().ir().roles[0].image;
        one.store.verify(image, None).unwrap();
        if seed == 0 {
            let entry = Label::parse("//task.star").unwrap();
            let plan = || {
                lang::evaluate(&entry, &mut &one.sources, &args, lang::Bounds::WORKFLOW).unwrap()
            };
            let isolated = builder::graph(one.placed.clone(), plan(), plan(), NonZeroUsize::MIN, 3);
            assert_eq!(one.placed, isolated.placed);
            for fault in [Config, Manifest, Missing] {
                let error = one.store.verify(image, Some(fault)).unwrap_err();
                assert!(error.contains(fault.expected()), "{error}");
            }
        }
        assert_eq!(one.builds, two.builds);
        assert_eq!(one.placed, two.placed);
        assert_eq!(paired, seed.is_multiple_of(5));
        assert_eq!(one.sources.texts(), two.sources.texts());
    }
}

const AGENT_OUTPUT: &str = "quoted \"text\"\nsecond line 🦀\n";

struct Judge<'a>(Setup<'a>);

impl Loader for Judge<'_> {
    fn load(&mut self, file: &Label) -> Result<String, String> {
        assert_eq!(file, &Label::parse("//verify.star")?);
        if matches!(self.0, Setup::Transfer) {
            return Ok(transfer::BODY.into());
        }
        if matches!(self.0, Setup::SharedOutput) {
            return Ok(r#"def train(target: Target, payload: Payload):
    target.put("/pumpkin/out/marker", payload)
    target.get("/pumpkin/out/marker")
    return {}

def final_call(target: Target, outputs):
    return {}
"#
            .into());
        }
        if let Setup::Job(body) = self.0 {
            return Ok(format!(
                "def train(target: Target, payload: Payload):\n    {body}\n\ndef final_call(target: Target, outputs):\n    return {{}}\n"
            ));
        }
        if let Setup::Target(call) = self.0 {
            return Ok(format!(
                "def final_call(target: Target, outputs):\n    {call}\n    return {{}}\n"
            ));
        }
        Ok(r#"def _read(target, role, payload):
    if payload == None:
        return None
    path = "/workspace/" + role
    target.put(path, payload)
    return target.get(path)

def final_call(target: Target, outputs):
    return {role: _read(target, role, payload) for role, payload in outputs.items()}
"#
        .into())
    }
}

#[derive(Clone, Copy)]
enum Setup<'a> {
    Complete,
    MissingWorkspace,
    ZeroGrace,
    SaveOnly,
    Model(u64),
    Job(&'a str),
    SharedOutput,
    Transfer,
    Target(&'a str),
}

fn fixture<T>(
    setup: Setup<'_>,
    agents: usize,
    run: impl FnOnce(&Placed, &runtime::task::Bodies<'_>) -> T,
) -> T {
    let mut ir = test_support::unrouted();
    let jobs = matches!(setup, Setup::Job(_) | Setup::SharedOutput);
    if jobs {
        ir["roles"][1]["runtime"]["target"]["lifetime"] = json!("work_phase");
        ir["roles"][0]["runtime"]["agent"]["grants"][0]["job"]["body"]["file"] =
            json!("//verify.star");
    } else {
        ir["roles"].as_array_mut().unwrap().remove(1);
    }
    if let Setup::Model(deadline) = setup {
        ir["deadline_seconds"] = json!(deadline);
        ir["roles"][0]["runtime"]["agent"]["egress"] = json!({
            "model": [{"api": "generate_content", "models": ["gemini"]}]
        });
    }
    let agent = &mut ir["roles"][0]["runtime"]["agent"];
    // The simulated image starts empty. The agent creates its workspace
    // before the fixture's two subdirectories.
    if matches!(setup, Setup::ZeroGrace) {
        agent["finalize_grace_seconds"] = json!(0);
    }
    if !matches!(setup, Setup::MissingWorkspace) {
        agent["dirs"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"path": "/workspace", "mode":"0755"}));
    }
    if matches!(setup, Setup::SaveOnly) {
        agent["grants"] = json!([{"name":"draft", "output":"save"}]);
    } else if !jobs {
        agent["grants"] = json!([{"name":"submit", "output":"submit"}]);
    }
    let roles = ir["roles"].as_array_mut().unwrap();
    if matches!(setup, Setup::Transfer) {
        transfer::runner(roles);
    }
    for index in 1..agents {
        let mut role = roles[0].clone();
        role["name"] = json!(format!("alternate{index}"));
        role["runtime"]["agent"]["grants"] = json!([
            {"name":"draft", "output":"save"},
            {"name":format!("answer{index}"), "output":"submit"}
        ]);
        roles.insert(index, role);
    }
    let workflow = Workflow::parse(&serde_json::from_value(ir).unwrap()).unwrap();
    let args = Args::parse([]).unwrap();
    worker::check(&workflow, &args).unwrap();
    let mut judge = Judge(setup);
    let mut keeping = bodies::Keeping::new(&mut judge);
    keeping.load(&workflow.final_call().body.file).unwrap();
    let sources = bodies::check(&workflow, keeping.kept(), &args).unwrap();
    let bodies = bodies::Bodies::new(&sources, &args).unwrap();
    let class = Class {
        offers: Offers {
            cpu_millis: NonZeroU64::new(8000).unwrap(),
            memory_bytes: NonZeroU64::new(32 << 30).unwrap(),
            gpu: None,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: false,
            assets: false,
            trusted: false,
        },
        startup_seconds: NonZeroU64::new(10).unwrap(),
        usd_per_hour: None,
    };
    let classes = BTreeMap::from([(Name::from_static("large"), class)]);
    let offers = BTreeMap::from([(Name::from_static("sim"), classes)]);
    let (placed, _) = placement::place(workflow, offers, Offer::declared).unwrap();
    run(&placed, &bodies)
}

fn schedule(seed: u64, fault: Option<runtime::SimulationFault>) -> runtime::Schedule {
    runtime::Schedule {
        seed,
        fault,
        reap: None,
    }
}

fn submit(grant: &'static str, payload: impl Into<Vec<u8>>) -> Vec<SimulationCall> {
    vec![SimulationCall::submit(
        Name::from_static(grant),
        payload.into(),
        true,
    )]
}

fn agent_calls() -> Vec<Vec<SimulationCall>> {
    vec![submit("submit", AGENT_OUTPUT)]
}

fn job_script(
    role: &'static str,
    grant: &'static str,
    payload: impl Into<Vec<u8>>,
    wait: Duration,
) -> runtime::SimulationScript<'static> {
    let work = runtime::AgentWork {
        jobs: vec![SimulationCall {
            grant: Name::from_static(grant),
            arguments: BTreeMap::new(),
            payload: payload.into(),
        }],
        session: None,
    };
    runtime::SimulationScript::Work {
        agents: BTreeMap::from([(Name::from_static(role), work)]),
        wait,
    }
}

fn drive(
    seed: u64,
    setup: Setup<'_>,
    model: &Simulated,
    calls: Vec<Vec<SimulationCall>>,
) -> Result<Simulation, Stopped> {
    fixture(setup, calls.len(), |placed, bodies| {
        simulate(
            placed,
            bodies,
            &task::single(model),
            schedule(seed, None),
            calls,
            Direct,
        )
        .and_then(|report| {
            if let Err(why) = &report.outcome {
                return Err(why.clone());
            }
            Ok(report)
        })
    })
}

fn provider() -> Simulated {
    Simulated::new(Daemon::new(NonZeroUsize::new(17).unwrap()))
}

fn assert_clean(live: &Inventory) {
    assert!(live.containers.is_empty());
    assert!(live.tasks.is_empty());
    assert!(live.snapshots.is_empty());
    assert!(live.leases.is_empty());
    assert!(live.logs.is_empty());
    assert!(live.pins.is_empty());
}

const AGENT: &str = "simulation.agent-0";
const JUDGE: &str = "simulation.job-0";

fn run(seed: u64, setup: Setup<'_>) -> Simulation {
    let model = provider();
    let report = drive(seed, setup, &model, agent_calls()).unwrap();
    let live = model.daemon.inventory();
    assert_clean(&live);
    assert_eq!(live.live_at_lease[JUDGE], 0);
    assert_eq!(live.reached[&Rpc::Prepare], 2);
    assert_eq!(live.reached[&Rpc::StartTask], 2);
    assert_eq!(live.reached[&Rpc::DeleteContainer], 2);
    report
}

#[test]
fn submitting_agent_and_judge_replay_across_short_io() {
    let report = run(7, Setup::Complete);
    let bytes = AGENT_OUTPUT.as_bytes();
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)));
    assert_eq!(
        report.payloads.get(&digest).map(AsRef::as_ref),
        Some(bytes),
        "{:?}",
        report.events
    );
    assert_eq!(report.sandboxes[&1][Path::new("/workspace/agent")], bytes);
    assert_eq!(report.files[Path::new("jobs/0/got/1/agent")], bytes);
    assert_eq!(
        report
            .outcome
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .values(),
        [(Name::from_static("agent"), json!(AGENT_OUTPUT))]
    );
    assert!(matches!(
        report.replies.as_slice(),
        [OpReply::Call(CallReply::Output(OutputReply {
            returned: Receipt::Accepted,
            ..
        }))]
    ));
    assert!(report.live.is_empty());
    assert_eq!(report.deleted, [0, 1]);
    assert!(
        report
            .trace
            .iter()
            .any(|(_, event)| matches!(event, Observation::Blocked(_, Interest::Write)))
    );
    assert!(
        report
            .trace
            .windows(2)
            .all(|events| events[0].0 <= events[1].0)
    );
    let log = &report.files[Path::new("log.jsonl")];
    assert_eq!(report.durable, log.len());
    assert!(log.ends_with(b"\n"));
    assert_eq!(report, run(7, Setup::Complete));
    let other = run(8, Setup::Complete);
    assert_ne!(report.trace, other.trace);
    assert_eq!(report.outcome, other.outcome);
}

#[test]
fn save_only_output_reaches_the_judge_without_finalizing() {
    let save = SimulationCall {
        grant: Name::from_static("draft"),
        arguments: BTreeMap::new(),
        payload: AGENT_OUTPUT.into(),
    };
    let report = drive(7, Setup::SaveOnly, &provider(), vec![vec![save]]).unwrap();
    let outcome = report.outcome.unwrap();
    assert!(!outcome.agents[0].output.as_ref().unwrap().finalized);
    assert_eq!(
        outcome.result.unwrap().values(),
        [(Name::from_static("agent"), json!(AGENT_OUTPUT))]
    );
}

#[test]
fn simulation_requires_a_fresh_clock() {
    let model = provider();
    model.daemon.clock.elapse(Duration::from_nanos(1));
    let error = drive(7, Setup::Complete, &model, agent_calls()).unwrap_err();
    assert!(error.to_string().contains("fresh provider"), "{error}");
    assert!(model.daemon.inventory().reached.is_empty());
}

fn request<'a>(
    placed: &'a Placed,
    bodies: &'a bodies::Bodies<'a>,
    name: &str,
    start: Duration,
) -> runtime::SimulationRun<'a> {
    runtime::SimulationRun {
        run: RunTag::try_from(name.to_owned()).unwrap(),
        start,
        recovery: runtime::SimulationRecovery::ReapAfter(Duration::from_secs(2)),
        placed,
        bodies,
        schedule: schedule(7, None),
        outputs: vec![submit("submit", name)],
        script: Direct,
    }
}

#[test]
fn a_run_requires_its_named_providers_on_the_same_clock() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let first = provider();
        let second = provider();
        let run = || vec![request(placed, bodies, "run", Duration::ZERO)];
        let mut services = task::single(&first);
        services.insert(Name::from_static("other"), &second);
        let mismatch = runtime::simulate_runs(&services, run()).unwrap_err();
        assert!(mismatch.to_string().contains("share a clock"));
        services.remove(&Name::from_static("sim"));
        let missing = runtime::simulate_runs(&services, run()).unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("missing simulated provider `sim`")
        );
        assert!(first.daemon.inventory().reached.is_empty());
        assert!(second.daemon.inventory().reached.is_empty());
    });
}

#[test]
fn overlapping_workflows_have_independent_records_and_deadlines() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let replay = || {
            let model = provider();
            let origin = Duration::from_hours(10);
            let stagger = Duration::from_micros(10);
            let runs = vec![
                request(placed, bodies, "first", origin),
                request(placed, bodies, "second", origin + stagger),
            ];
            let results = runtime::simulate_runs(&task::single(&model), runs).unwrap();
            let live = model.daemon.inventory();
            assert_clean(&live);
            let at = |id: &str, rpc| {
                live.lifecycle[id]
                    .iter()
                    .find(|(_, op)| *op == rpc)
                    .unwrap()
                    .0
            };
            assert!(at("first.agent-0", Rpc::StartTask) < at("second.agent-0", Rpc::KillTask));
            assert!(at("second.agent-0", Rpc::StartTask) < at("first.agent-0", Rpc::KillTask));
            for ((name, start), result) in [("first", origin), ("second", origin + stagger)]
                .into_iter()
                .zip(&results)
            {
                let report = result.as_ref().unwrap();
                let receipt = &report.files[Path::new(ownership::FILE)];
                ownership::Snapshot::read(name, &receipt[..]).unwrap();
                assert!(ownership::Snapshot::read("other", &receipt[..]).is_err());
                assert_eq!(
                    report.files[Path::new("jobs/0/got/1/agent")],
                    name.as_bytes()
                );
                let log = &report.files[Path::new("log.jsonl")];
                let started: serde_json::Value =
                    serde_json::from_slice(log.split(|b| *b == b'\n').next().unwrap()).unwrap();
                assert_eq!(started["event"]["unix_ns"], start.as_nanos().to_string());
                assert_eq!(
                    started["event"]["hard_end_ns"],
                    decision::lasts(placed).as_nanos().to_string()
                );
                assert!(report.outcome.is_ok());
                assert_eq!(report.cleanup_error, None);
                assert_eq!(report.deleted, [0, 1]);
                assert!(
                    at(&format!("{name}.agent-0"), Rpc::DeleteContainer)
                        < at(&format!("{name}.job-0"), Rpc::CreateTask)
                );
            }
            results
        };
        assert_eq!(replay(), replay());
    });
}

#[test]
fn another_run_can_finish_between_driver_loss_and_recovery() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let model = provider();
        let mut lost = request(placed, bodies, "lost", Duration::ZERO);
        lost.schedule.fault = Some(runtime::SimulationFault::CrashAfterReply);
        let second = request(placed, bodies, "second", Duration::from_secs(1));
        let runs = runtime::simulate_runs(&task::single(&model), vec![second, lost]).unwrap();
        let second = runs[0].as_ref().unwrap();
        let lost = runs[1].as_ref().unwrap();
        assert!(second.outcome.is_ok());
        assert_eq!(second.cleanup_error, None);
        assert_eq!(second.deleted, [0, 1]);
        assert!(lost.outcome.is_err());
        assert_eq!(lost.deleted, [0]);
        assert!(lost.before_reap.is_some());
        assert!(lost.trace.iter().any(|(at, event)| matches!(
            event,
            Observation::Recovered {
                claims: 1,
                published: false
            }
        ) && *at >= Duration::from_secs(2)));
        let live = model.daemon.inventory();
        assert_clean(&live);
        assert!(live.live_at_lease["second.agent-0"] > 0);
        let finished = live.lifecycle["second.job-0"].last().unwrap().0;
        assert!(
            live.lifecycle["lost.agent-0"]
                .iter()
                .any(|(at, rpc)| *rpc == Rpc::KillTask && *at > finished)
        );
    });
}

#[test]
fn a_second_submission_cannot_sweep_a_hidden_task() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let model = provider();
        model.daemon.arm(
            Fault::DelayedTask {
                invisible: NonZeroU32::new(2).unwrap(),
            },
            0,
        );
        let first = simulate(
            placed,
            bodies,
            &task::single(&model),
            schedule(7, None),
            agent_calls(),
            Direct,
        )
        .unwrap();
        assert!(first.outcome.is_err());
        assert!(model.daemon.inventory().tasks.contains_key(AGENT));
        let seen = model.daemon.inventory().reached.clone();
        let next = simulate(
            placed,
            bodies,
            &task::single(&model),
            schedule(7, None),
            agent_calls(),
            Direct,
        );
        assert!(next.is_err());
        let runs =
            ["simulation", "other"].map(|name| request(placed, bodies, name, Duration::ZERO));
        assert!(runtime::simulate_runs(&task::single(&model), runs.into()).is_err());
        let state = model.daemon.inventory();
        assert_eq!(state.reached, seen);
        assert!(state.tasks.contains_key(AGENT));
    });
}

#[test]
fn a_signal_during_readback_still_collects_the_shared_targets_output() {
    fixture(Setup::SharedOutput, 1, |placed, bodies| {
        let run = |fault| {
            let model = provider();
            let report = simulate(
                placed,
                bodies,
                &task::single(&model),
                schedule(7, fault),
                agent_calls(),
                job_script("agent", "train", AGENT_OUTPUT, Duration::from_mins(1)),
            )
            .unwrap();
            assert_clean(&model.daemon.inventory());
            report
        };
        let normal = run(None);
        let at = normal
            .trace
            .iter()
            .find_map(|(at, event)| {
                matches!(event, Observation::Tree(runtime::TreeOperation::Open)).then_some(*at)
            })
            .unwrap();
        let report = run(Some(runtime::SimulationFault::InterruptAfter(at)));
        assert_eq!(
            report.outcome.unwrap_err(),
            Stopped::Interrupted(runtime::Signal::Term)
        );
        for path in ["jobs/0/got/1/marker", "shared/trainer/out/marker"] {
            assert_eq!(report.files[Path::new(path)], AGENT_OUTPUT.as_bytes());
        }
        assert!(report.trace.last().unwrap().0 < Duration::from_secs(1));
    });
}

#[test]
fn interrupted_collection_does_not_delay_another_driver() {
    fixture(Setup::Job("return {}"), 1, |placed, bodies| {
        fixture(Setup::Complete, 1, |other, scripts| {
            for start in [4500, 5100] {
                let model = provider();
                let mut first = request(placed, bodies, "first", Duration::ZERO);
                first.schedule.fault = Some(runtime::SimulationFault::InterruptStalled(
                    Duration::from_millis(5),
                ));
                first.script = job_script("agent", "train", "first", Duration::from_mins(1));
                let second = request(other, scripts, "second", Duration::from_micros(start));
                let reports =
                    runtime::simulate_runs(&task::single(&model), vec![first, second]).unwrap();
                let stalled = reports[0].as_ref().unwrap();
                assert!(matches!(stalled.outcome, Err(Stopped::Interrupted(_))));
                assert!(stalled.trace.last().unwrap().0 >= Duration::from_secs(10));
                let healthy = reports[1].as_ref().unwrap();
                let scores = healthy.outcome.as_ref().unwrap().result.as_ref().unwrap();
                assert_eq!(
                    scores.values(),
                    [(Name::from_static("agent"), json!("second"))]
                );
                assert!(healthy.trace.last().unwrap().0 < Duration::from_secs(1));
                let state = model.daemon.inventory();
                assert_clean(&state);
                let finished = state.lifecycle["second.job-0"].last().unwrap().0;
                assert!(finished < Duration::from_secs(1));
            }
        });
    });
}

#[test]
fn repeated_recovery_yields_to_another_driver() {
    use runtime::ReapCrash::{AfterReceipt, BeforeReceipt};

    fixture(Setup::Complete, 1, |placed, bodies| {
        let replay = |interruption, at| {
            let model = provider();
            let mut lost = request(placed, bodies, "lost", Duration::ZERO);
            lost.schedule.fault = Some(runtime::SimulationFault::CrashAfterReply);
            lost.schedule.reap = Some(interruption);
            let healthy = request(placed, bodies, "other", at);
            let reports =
                runtime::simulate_runs(&task::single(&model), vec![lost, healthy]).unwrap();
            assert_clean(&model.daemon.inventory());
            reports
        };
        for crash in [BeforeReceipt, AfterReceipt] {
            let baseline = replay(crash, Duration::from_secs(3));
            let recovery = baseline[0]
                .as_ref()
                .unwrap()
                .trace
                .iter()
                .filter_map(|(at, event)| {
                    matches!(event, Observation::Recovered { .. }).then_some(*at)
                })
                .collect::<Vec<_>>();
            assert_eq!(recovery.len(), 2);
            for restart in recovery {
                let start = restart + Duration::from_micros(10);
                let reports = replay(crash, start);
                let lost = reports[0].as_ref().unwrap();
                assert!(lost.outcome.is_err());
                assert!(lost.live.is_empty());
                assert!(
                    lost.trace
                        .iter()
                        .any(|(_, event)| *event == Observation::ReapCrash(crash))
                );
                let healthy = reports[1].as_ref().unwrap();
                assert!(healthy.outcome.is_ok());
                let admitted = start + healthy.trace[0].0;
                assert_eq!(lost.trace.last().unwrap().1, Observation::Reaped);
                assert!(admitted < lost.trace.last().unwrap().0);
            }
        }
    });
}

#[test]
fn capacity_is_held_until_driver_exit() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let model = provider();
        let mut runs: Vec<_> = ["one", "two", "three", "four"]
            .map(|name| request(placed, bodies, name, Duration::ZERO))
            .into();
        runs.push(request(placed, bodies, "later", Duration::from_secs(1)));
        let results = runtime::simulate_runs(&task::single(&model), runs).unwrap();
        let refused = results[3].as_ref().unwrap_err();
        assert!(
            refused.to_string().contains("hold 24 of the 24"),
            "{refused}"
        );
        for index in [0, 1, 2, 4] {
            assert!(results[index].as_ref().unwrap().outcome.is_ok());
        }
        let state = model.daemon.inventory();
        assert!(!state.lifecycle.contains_key("four.agent-0"));
        assert_clean(&state);
    });
}

#[test]
fn duplicate_run_tags_are_rejected_before_launch() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let model = provider();
        let runs =
            [Duration::ZERO, Duration::from_secs(1)].map(|at| request(placed, bodies, "same", at));
        assert!(runtime::simulate_runs(&task::single(&model), runs.into()).is_err());
        assert!(model.daemon.inventory().reached.is_empty());
    });
}

#[test]
fn invalid_submissions_do_not_abandon_an_admitted_run() {
    use runtime::SimulationFault::{DelayAdmission, DelayVerdictFile};

    #[derive(Clone, Copy, Debug)]
    enum Invalid {
        Duplicate,
        OverCapacity,
        MissingOutputs,
        LateStart,
        RecordDelay,
        PastPoll,
        RepeatedPoll,
    }

    fixture(Setup::Complete, 1, |placed, bodies| {
        for invalid in [
            Invalid::Duplicate,
            Invalid::OverCapacity,
            Invalid::MissingOutputs,
            Invalid::LateStart,
            Invalid::RecordDelay,
            Invalid::PastPoll,
            Invalid::RepeatedPoll,
        ] {
            let model = provider();
            let capacity = if matches!(invalid, Invalid::OverCapacity) {
                1
            } else {
                3
            };
            let mut polls = 0;
            let providers = task::single(&model);
            let result = runtime::simulate_schedule(&providers, capacity, |now, batch| {
                polls += 1;
                if now.is_zero() {
                    let mut run = request(placed, bodies, "running", now);
                    run.schedule.fault = Some(DelayAdmission(Duration::from_secs(2)));
                    batch.push(run);
                    return Some(Duration::from_millis(12));
                }
                assert_eq!(polls, 2);
                let running = model.daemon.inventory();
                assert!(running.tasks.contains_key("running.agent-0"));
                batch.push(request(placed, bodies, "pending", now));
                match invalid {
                    Invalid::Duplicate => batch.push(request(placed, bodies, "running", now)),
                    Invalid::OverCapacity => {}
                    Invalid::MissingOutputs => {
                        let mut run = request(placed, bodies, "broken", now);
                        run.outputs.clear();
                        batch.push(run);
                    }
                    Invalid::LateStart => {
                        batch.push(request(placed, bodies, "late", Duration::ZERO));
                    }
                    Invalid::RecordDelay => {
                        let mut run = request(placed, bodies, "overflow", now);
                        run.schedule.fault = Some(DelayVerdictFile(Duration::MAX));
                        batch.push(run);
                    }
                    Invalid::PastPoll => return Some(Duration::from_millis(1)),
                    Invalid::RepeatedPoll => return Some(now),
                }
                None
            });
            assert!(result.is_err(), "{invalid:?}");
            assert_eq!(polls, 2);
            let state = model.daemon.inventory();
            assert_clean(&state);
            assert!(state.lifecycle.contains_key("running.job-0"));
            assert_eq!(state.reached[&Rpc::CreateLease], 2);
        }
    });
}

#[test]
fn judge_reads_each_agents_own_output() {
    let model = provider();
    let report = drive(
        19,
        Setup::Complete,
        &model,
        vec![
            submit("submit", AGENT_OUTPUT),
            submit("answer1", ""),
            submit("answer2", "third"),
        ],
    )
    .unwrap();
    assert_eq!(report.files[Path::new("jobs/0/got/2/alternate1")], b"");
    assert_eq!(
        report.outcome.unwrap().result.unwrap().values(),
        [
            (Name::from_static("agent"), json!(AGENT_OUTPUT)),
            (Name::from_static("alternate1"), json!("")),
            (Name::from_static("alternate2"), json!("third")),
        ]
    );
    assert_clean(&model.daemon.inventory());
}

#[test]
fn the_judge_checks_each_stored_payload_before_delivery() {
    let setup = Setup::Target(
        r#"target.put("/workspace/full", outputs["agent"])
    target.get("/workspace/full")
    target.put("/workspace/split", outputs["alternate1"])"#,
    );
    fixture(setup, 2, |placed, bodies| {
        let run = |first: &str, second: &str, fault| {
            let model = provider();
            let calls = vec![submit("submit", first), submit("answer1", second)];
            let report = simulate(
                placed,
                bodies,
                &task::single(&model),
                schedule(19, fault),
                calls,
                Direct,
            )
            .unwrap();
            assert_clean(&model.daemon.inventory());
            report
        };
        let full = "x".repeat(schema::frame::MAX_BODY_BYTES);
        let split = format!("{full}y");
        let valid = run(&full, &split, None);
        valid.outcome.unwrap().result.unwrap();
        let fetched = &valid.files[Path::new("jobs/0/got/1/full")];
        let delivered = &valid.sandboxes[&2][Path::new("/workspace/split")];
        assert_eq!(fetched, full.as_bytes());
        assert_eq!(delivered, split.as_bytes());

        // A longer substitute starts with the entire expected payload.
        for other in ["ab", "abd", "abcd"] {
            let fault = runtime::SimulationFault::SwapPayload;
            let report = run("abc", other, Some(fault));
            let hits = report
                .trace
                .iter()
                .filter(|(_, event)| *event == Observation::Injected(fault));
            assert_eq!(hits.count(), 1);
            let outcome = report.outcome.unwrap();
            let first = outcome.agents[0].output.as_ref().unwrap();
            let second = outcome.agents[1].output.as_ref().unwrap();
            assert!(first.finalized && second.finalized);
            let digest = &first.payload.digest;
            let replaced = &second.payload.digest;
            assert_eq!(&*report.payloads[digest], other.as_bytes());
            assert_eq!(&*report.payloads[replaced], b"abc");
            let Err(decision::Failure::Error(reason)) = outcome.result else {
                panic!("the judge accepted a changed payload");
            };
            let path = format!("payloads/{}", digest.hex());
            let expected = if other.len() > 3 {
                format!("{path}: file exceeds the recorded payload size")
            } else {
                format!(
                    "{path} holds {} bytes of digest {}: expected the payload's 3 bytes of digest {}",
                    other.len(),
                    replaced.as_str(),
                    digest.as_str()
                )
            };
            assert!(reason.contains(&expected), "{reason}");
            assert!(!report.sandboxes[&2].contains_key(Path::new("/workspace/full")));
        }
    });
}

#[test]
fn failed_setup_tears_down_the_agent_once_before_judging() {
    let report = run(7, Setup::MissingWorkspace);
    assert!(
        matches!(&report.outcome.as_ref().unwrap().agents[0].work_end, WorkEnd::AgentFailed(why) if why.contains("workspace/.codex"))
    );
    let torn_down = report
        .events
        .iter()
        .filter(|(_, event, _)| matches!(event, Event::AgentTornDown { .. }))
        .count();
    assert_eq!(torn_down, 1);
    let judgments = report
        .events
        .iter()
        .flat_map(|(_, _, actions)| actions)
        .filter(|action| matches!(action, Action::StartFinalCall { .. }))
        .count();
    assert_eq!(judgments, 1);
    assert_eq!(report.deleted, [0, 1]);
    assert!(report.live.is_empty());
}

fn replay(seed: &str) -> serde_json::Value {
    focused("driver", seed)
}

fn focused(suite: &str, seed: &str) -> serde_json::Value {
    simulator(&["--only", suite, "--seed", seed, "--count", "1"]).unwrap()
}

fn simulator(args: &[&str]) -> Result<serde_json::Value, process::Failure> {
    let mut command = process::command(env!("CARGO_BIN_EXE_simulator"), Environment::Inherited);
    command.args(args);
    let output = process::run(
        &mut command,
        Run::new(Bound::Within(Duration::from_secs(4)), Echo::Silent),
    )?;
    Ok(serde_json::from_slice(&output.stdout).unwrap())
}

#[test]
fn reduced_choices_rebuild_and_check_the_workflow() {
    let replay = |suite, choices| {
        simulator(&["--seed", "6", "--count", "1", "--only", suite, choices]).unwrap()
    };
    let graph = replay("topology", "--choices=000101");
    assert_eq!(graph, replay("topology", "--choices=0001010000"));
    assert_eq!(graph["topology"]["agents"], json!({"2": 1}));
    assert_eq!(
        graph["topology"]["outputs"],
        json!({"empty": 1, "absent": 1})
    );
    assert_eq!(graph["topology"]["images"], 2);
    let language = replay("language", "--choices=");
    assert_eq!(language["language"]["operations"], json!({"affine": 2}));
    assert_eq!(
        language["language"]["rejections"],
        json!({"private_load": 1})
    );
    let driver = replay("driver", "--choices=");
    assert_eq!(driver["workloads"], json!({"hello": 1}));
    assert_eq!(driver["faults"], json!({"Before(CreateLease)": 1}));
}

#[test]
fn replay_requires_one_generated_case_and_whole_bytes() {
    for (suite, count, choices, expected) in [
        ("topology", "2", "00", "--count 1"),
        ("mixed", "1", "", "generated workload"),
        ("driver", "1", "0", "hexadecimal"),
        ("language", "1", "+0", "hexadecimal"),
        ("driver", "1", &"00".repeat(33), "32 choice bytes"),
        ("topology", "1", &"00".repeat(257), "256 hexadecimal"),
    ] {
        let result = simulator(&[
            "--seed",
            "0",
            "--count",
            count,
            "--only",
            suite,
            "--choices",
            choices,
        ]);
        let error = result.unwrap_err();
        assert!(error.reported().contains(expected), "{error}");
    }
    let error = simulator(&["--seed", "0", "--count", "1", "--choices="]).unwrap_err();
    assert!(error.reported().contains("--only"), "{error}");
}

#[test]
fn provider_replays_include_build_contention_and_driver_loss() {
    for suite in ["mixed", "hosted"] {
        let complete = focused(suite, "0");
        let interrupted = focused(suite, "1");
        assert_eq!(complete["images_built"], 4);
        assert_eq!(complete["build_cache_hits"], 2);
        assert_eq!(complete["contended_locks"], 3);
        assert_eq!(complete["builder_retries"], 0);
        assert_eq!(interrupted["images_built"], 3);
        assert_eq!(interrupted["build_cache_hits"], 0);
        assert_eq!(interrupted["contended_locks"], 1);
        assert_ne!(complete["trace_sha256"], interrupted["trace_sha256"]);
        assert_eq!(focused(suite, "60")["builder_retries"], 1);
    }
}

fn replay_mixed(seed: &str, case: &str) {
    assert_eq!(focused("mixed", seed)["mixed_providers"], json!({case: 1}));
}

fn replay_hosted(seed: &str, case: &str) {
    assert_eq!(focused("hosted", seed)["mixed_providers"], json!({case: 1}));
}

#[test]
fn a_relative_clock_can_run_out_of_time_before_the_next_observation() {
    let mut model = provider();
    let clock = &mut model.daemon.clock;
    let offset = Duration::from_nanos(1);
    clock.elapse(offset);
    *clock = clock.since(offset);
    let result = runtime::simulate_schedule(&task::single(&model), 0, |now, _| {
        assert!(now.is_zero());
        Some(Duration::MAX)
    });
    assert!(result.unwrap_err().to_string().contains("cannot reach"));
}

#[test]
fn a_service_outlives_the_driver_but_cannot_extend_the_observation_window() {
    use std::cell::Cell;

    struct Alarm {
        daemon: Simulated,
        every: Duration,
        next: Cell<Duration>,
    }

    impl provider::Simulated for Alarm {
        fn clock(&self) -> stdx::time::Virtual {
            self.daemon.clock()
        }

        fn backend(&self) -> provider::simulation::Backend<'_> {
            self.daemon.backend()
        }

        fn advance(&self, now: Duration) -> Option<Duration> {
            assert_eq!(self.clock().now(), now);
            let next = self.next.get();
            assert!(now <= next);
            if next == now {
                self.next.set(now + self.every);
            }
            Some(self.next.get())
        }
    }

    let day = Duration::from_hours(24);
    fixture(Setup::Complete, 1, |placed, bodies| {
        let alarm = Alarm {
            daemon: provider(),
            every: day,
            next: Cell::new(Duration::from_nanos(1)),
        };
        let mut providers = task::single(&alarm.daemon);
        providers.insert(Name::from_static("timer"), &alarm);
        let runs = vec![request(placed, bodies, "busy", Duration::ZERO)];
        let results = runtime::simulate_runs(&providers, runs).unwrap();
        let report = results[0].as_ref().unwrap();
        assert!(report.outcome.as_ref().unwrap().result.is_ok());
        assert_eq!(alarm.next.get(), day + Duration::from_nanos(1));
    });
    for every in [day, Duration::ZERO] {
        let alarm = Alarm {
            daemon: provider(),
            every,
            next: Cell::new(day),
        };
        let mut polls = 0;
        let result = runtime::simulate_schedule(&task::single(&alarm), 0, |now, _| {
            polls += 1;
            if now.is_zero() {
                return Some(250 * day);
            }
            assert_eq!(now, 250 * day);
            assert_eq!(alarm.next.get(), 251 * day);
            None
        });
        if every.is_zero() {
            assert!(result.is_err());
            assert_eq!(polls, 1);
        } else {
            assert_eq!(result.unwrap().len(), 0);
            assert_eq!(polls, 2);
            assert_eq!(alarm.next.get(), 251 * day);
        }
    }
}

#[test]
fn five_callers_can_share_a_work_target_and_revisit_its_files() {
    let graph = &focused("topology", "171")["topology"];
    assert_eq!(graph["platforms"], json!({"containerd":1}));
    assert_eq!(graph["callers"], json!({"1":1,"5":1}));
    assert_eq!(graph["shared"], 8);
    assert_eq!(graph["revisited"], 2);
    assert!(graph["busy"].as_u64().unwrap() > 0);
    assert_eq!(graph["body_leases"], 7);
    assert_eq!(graph["agent_leases"], 3);
    assert_eq!(graph["copies"], 14);
    assert_eq!(graph["merges"], 1);
    assert_eq!(graph["parallel_builds"], 1);
    assert_eq!(
        graph["outputs"],
        json!({"absent":2,"empty":1,"save":1,"submit":1})
    );
}

#[test]
fn agents_and_targets_select_runner_members_on_two_providers() {
    let graph = &focused("topology", "315")["topology"];
    assert_eq!(graph["platforms"], json!({"mixed":1}));
    assert_eq!(graph["agents"], json!({"5":1}));
    assert_eq!(graph["companions"], 11);
    assert_eq!(graph["agent_leases"], 2);
    assert_eq!(graph["body_leases"], 5);
    assert_eq!(graph["per_call"], 5);
    assert_eq!(graph["shared"], 3);
    assert_eq!(
        graph["outputs"],
        json!({"empty":2,"finish":1,"save_finish":1,"submit":1})
    );
}

#[test]
fn a_single_agent_can_use_a_runner_without_a_job_target() {
    let graph = &focused("topology", "43")["topology"];
    assert_eq!(graph["platforms"], json!({"modal":1}));
    assert_eq!(graph["targets"], json!({"0":1}));
    assert_eq!(graph["agent_leases"], 1);
    assert_eq!(graph["outputs"], json!({"save":1}));
}

#[test]
fn judging_waits_for_both_providers_in_either_release_order() {
    replay_mixed("0", "ModalFirst");
    replay_mixed("16", "Ec2First");
    replay_mixed("128", "SlowConfirmation");
    replay_hosted("8", "RunpodFirst");
    replay_hosted("24", "DaytonaFirst");
}

#[test]
fn a_rejected_identity_leaves_the_other_providers_agent_running() {
    replay_mixed("32", "WrongInstance");
    replay_mixed("48", "WrongGrant");
}

#[test]
fn a_lost_deletion_reply_blocks_judging_on_another_provider() {
    replay_mixed("64", "LostDeletion");
}

#[test]
fn recovery_reclaims_both_providers_launches_after_driver_loss() {
    replay_mixed("80", "LostDriver");
    replay_mixed("144", "LateCommit");
}

#[test]
fn a_later_reap_distinguishes_confirmed_timeout_from_an_unavailable_id() {
    replay_mixed("160", "GuestTimer");
    replay_mixed("176", "BackupTimer");
    replay_mixed("192", "AgedOut");
    replay_mixed("208", "PostVerdict");
}

#[test]
fn unclaimed_launches_can_outlive_their_driver_and_expire_before_reap() {
    replay_mixed("224", "Unprotected");
    replay_mixed("240", "ExpiredLaunch");
}

#[test]
fn a_missing_preview_or_changed_port_fails_only_its_agent() {
    replay_hosted("104", "RemappedPort");
    replay_hosted("120", "RejectedPreview");
}

#[test]
fn unconfirmed_deletion_blocks_judging_and_keeps_the_claim() {
    replay_hosted("56", "PendingDaytona");
    replay_hosted("72", "LostTermination");
}

#[test]
fn a_missing_sandbox_after_a_lost_reply_leaves_an_outstanding_claim() {
    replay_hosted("200", "LostTerminationReply");
}

#[test]
fn recovery_matches_both_runs_and_launch_names_after_stale_listings() {
    replay_hosted("40", "LostLaunches");
    replay_hosted("88", "HostedDriverLoss");
    replay_mixed("336", "ConcurrentReap");
}

#[test]
fn regions_inspect_equal_sandbox_ids_independently() {
    replay_mixed("96", "SlowListing");
}

#[test]
fn a_malformed_instance_id_requires_lookup_before_judging() {
    replay_mixed("112", "MalformedId");
}

#[test]
fn shared_jobs_retry_a_busy_target_before_admission() {
    let batch = replay("63");
    assert_eq!(batch["busy_retries"], 1);
    assert_eq!(batch["shared_jobs"], 2);
}

fn replay_pair(seed: &str, overlap: u64, retries: u64) -> serde_json::Value {
    let batch = replay(seed);
    assert_eq!(batch["overlapping_pairs"], 1);
    assert_eq!(batch["built_during_execution"], overlap);
    assert_eq!(batch["builder_retries"], retries);
    assert_eq!(batch, replay(seed));
    batch
}

#[test]
fn paired_workflows_can_finish_building_together() {
    replay_pair("5", 0, 0);
    replay_pair("15", 0, 0);
}

#[test]
fn paired_workflows_start_execution_as_their_images_become_ready() {
    assert_eq!(replay_pair("660", 1, 0)["config_uploads"], 4);
    assert_eq!(replay_pair("140", 1, 1)["config_uploads"], 5);
}

#[test]
fn paired_workflows_keep_saving_across_a_build_retry_on_fast_sockets() {
    replay_pair("87580", 1, 1);
    replay_pair("107660", 1, 1);
}

#[test]
fn paired_workflows_keep_saving_with_the_frontier_cs_profile() {
    let batch = replay_pair("3789704316111589900", 1, 1);
    assert_eq!(batch["workloads"]["frontier_cs"], 1);
}

#[test]
fn paired_workflows_preserve_the_hidden_task_cleanup_replay() {
    let batch = replay_pair("139900", 1, 1);
    assert_eq!(batch["retried_deletions"], 1);
}

#[test]
fn output_histories_reach_replacement_refusal_and_both_race_orders() {
    let changes = &replay("27")["outputs"];
    for event in ["replaced", "refused_replacement", "refused_after_lock"] {
        assert!(changes[event].as_u64().unwrap() > 0, "{event}");
    }
    assert_eq!(replay("43")["outputs"]["raced_without_grace"], 1);
    let first = &replay("77")["outputs"];
    assert_eq!(first["raced"], json!([1, 0]));
    assert_eq!(first["finish_saved"], 1);
    assert_eq!(replay("141")["outputs"]["raced"], json!([0, 1]));
    assert_eq!(replay("83")["outputs"]["finish_absent"], 1);
    assert_eq!(replay("84")["outputs"]["interrupted_replacement"], 1);
    assert_eq!(replay("301")["outputs"]["interrupted_replacement"], 1);
}

#[test]
fn a_rejected_second_companion_releases_one_runner() {
    let batch = replay("944");
    assert_eq!(
        batch["faults"],
        json!({"Modal(RejectCompanion,Immediate)": 1})
    );
    assert_eq!(batch["judged"], 1);
    assert_eq!(batch["companion_sessions"], 0);
}

#[test]
fn one_listing_spans_admission_or_the_cleanup_barrier() {
    for (seed, agents) in [("274", 3), ("507", 2)] {
        let batch = replay(seed);
        assert_eq!(batch["faults"], json!({"Ec2(Clean,SlowList)": 1}));
        assert_eq!(batch["widths"][agents.to_string()], 1);
        assert_eq!(batch["judged"], 1);
    }
}

#[test]
fn shutdown_sweeps_cloud_allocations_that_arrive_after_the_signal() {
    for (seed, provider) in [("1849", "Modal"), ("1870", "Ec2")] {
        let batch = replay(seed);
        assert_eq!(
            batch["faults"],
            json!({format!("{provider}(Clean,Immediate)"): 1})
        );
        assert_eq!(batch["injected"], json!({"InterruptAfter(1ms)": 1}));
        assert_eq!(batch["stopped"], 1);
    }
}

#[test]
fn a_stalled_work_target_does_not_delay_other_sandboxes_shutdown_timers() {
    let batch = replay("165");
    assert_eq!(batch["faults"], json!({"Ec2(Clean,Staggered)": 1}));
    assert_eq!(batch["injected"], json!({"InterruptStalled(15ms)": 1}));
    assert_eq!(batch["stopped"], 1);
}

#[test]
fn a_lost_delete_cancels_a_running_setup_or_a_visibility_retry() {
    for (seed, provider, commands) in [
        ("4848", "Modal", 7),
        ("26797", "Ec2", 13),
        ("12426", "Ec2", 14),
        ("24569", "Ec2", 20),
    ] {
        let batch = replay(seed);
        assert_eq!(
            batch["faults"],
            json!({format!("{provider}(LostDelete,DelayedLaunch)"): 1})
        );
        assert_eq!(batch["reached"], json!({provider: commands}));
        assert_eq!(batch["cleanup_failed"], 1);
        assert_eq!(batch["stopped"], 1);
        assert_eq!(batch["copies"]["retained"], 1);
    }
}

#[test]
fn failed_ec2_pulls_and_changed_asset_bytes_both_prevent_admission() {
    for (seed, fault, assets) in [("17001", "Pull", 0), ("1678", "CorruptAsset", 1)] {
        let batch = replay(seed);
        assert_eq!(batch["asset_runs"], assets);
        assert_eq!(
            batch["faults"],
            json!({format!("Ec2({fault},Immediate)"): 1})
        );
        assert_eq!(batch["faulted_agents"], json!({"0": 1}));
        assert_eq!(batch["judged"], 1);
    }
}

#[test]
fn cancelled_ec2_publication_retries_then_reuses_one_image_for_two_agents() {
    let batch = replay("200");
    assert_eq!(batch["ec2_asset_retries"], 1);
    assert_eq!(batch["widths"], json!({"2": 1}));
    assert_eq!(batch["judged"], 1);
}

#[test]
fn a_crash_between_launches_preserves_every_unconfirmed_intent() {
    for (seed, provider, pending) in [
        ("789", "Modal", 0),
        ("1104", "Ec2", 0),
        ("371", "Modal", 0),
        ("1920", "Modal", 1),
        ("779", "Ec2", 1),
        ("15292", "Modal", 2),
        ("1724", "Modal", 3),
    ] {
        let batch = replay(seed);
        if seed == "779" {
            assert_eq!(batch["asset_runs"], 1);
        }
        assert_eq!(batch["pending_launches"], pending);
        assert_eq!(batch["copies"]["retained"], u64::from(pending > 0));
        assert_eq!(batch["widths"], json!({"3": 1}));
        assert_eq!(
            batch["recovered"],
            json!({format!("{provider}(CrashAfterDispatch(2))"): 1})
        );
    }
}

#[test]
fn an_unwritten_id_blocks_deletion_until_reap_recovers_it_by_launch_name() {
    for (provider, repaired, unwritten) in [("Ec2", "37", "966"), ("Modal", "361", "1036")] {
        let batch = replay(repaired);
        assert_eq!(
            batch["faults"],
            json!({format!("{provider}(Clean,Immediate)"): 1})
        );
        assert_eq!(batch["injected"], json!({"FailAllocationWrite": 1}));
        assert_eq!(batch["judged"], 1);
        let batch = replay(unwritten);
        assert_eq!(
            batch["recovered"],
            json!({format!("{provider}(CrashAfterFailedRepair)"): 1})
        );
        assert_eq!(batch["judged"], 0);
        assert_eq!(batch["restarts"], 2);
    }
}

#[test]
fn every_order_of_two_copy_acknowledgments_around_a_reap() {
    for (seed, fault) in [("197", "CrashAfterVerdict"), ("2336", "LoseLinkedVerdict")] {
        let batch = replay(seed);
        assert_eq!(batch["injected"], json!({fault: 1}));
        assert_eq!(batch["copies"]["stale_by_order"], json!([14, 12, 4]));
    }
}

#[test]
fn reap_installs_a_staged_id_before_deleting_after_two_torn_writes() {
    for (provider, seed) in [("Ec2", "515"), ("Modal", "45")] {
        let batch = replay(seed);
        assert_eq!(
            batch["recovered"],
            json!({format!("{provider}(CrashAfterTornAllocation)"): 1})
        );
        assert_eq!(
            batch["interrupted_reaps"],
            json!({format!("{provider}(BeforeReceipt)"): 1})
        );
        assert_eq!(batch["judged"], 0);
    }
}

#[test]
fn failed_withdrawal_sync_stops_the_run_without_looking_up_an_unsent_launch() {
    for (seed, provider) in [("2205", "Ec2"), ("3625", "Modal")] {
        let batch = replay(seed);
        assert_eq!(
            batch["faults"],
            json!({format!("{provider}(Clean,Immediate)"): 1})
        );
        assert_eq!(batch["injected"], json!({"FailWithdrawalSync": 1}));
        assert_eq!(batch["judged"], 0);
    }
}

#[test]
fn a_queued_launch_expires_while_another_can_still_start() {
    replay_hosted("136", "QueuedLaunch");
}

#[test]
fn a_helper_that_stopped_before_sending_the_launch_leaves_no_claim() {
    let batch = replay("94");
    assert_eq!(batch["faults"], json!({"Modal(Unsent,Immediate)": 1}));
    assert_eq!(batch["faulted_agents"], json!({"0": 1}));
    assert_eq!(batch["judged"], 1);
}

#[test]
fn a_missing_launch_reply_blocks_judging_until_the_provider_confirms_release() {
    for (provider, unsent, hidden, pending) in [
        ("Ec2", "1785", "820", "10788"),
        ("Modal", "511", "1441", "3384"),
    ] {
        let batch = replay(unsent);
        assert_eq!(
            batch["faults"],
            json!({format!("{provider}(Clean,Immediate)"): 1})
        );
        assert_eq!(batch["injected"], json!({"FailSpawn": 1}));
        assert_eq!(batch["judged"], 1);
        for (seed, visibility, judged) in [(hidden, "HiddenList", 1), (pending, "HiddenLaunch", 0)]
        {
            let batch = replay(seed);
            assert_eq!(
                batch["faults"],
                json!({format!("{provider}(LostLaunch,{visibility})"): 1})
            );
            assert_eq!(batch["judged"], judged);
            assert_eq!(batch["pending_launches"], 1 - judged);
        }
    }
}

#[test]
fn seeded_write_failures_reach_their_distinct_steps() {
    for (seed, step) in [
        ("906", "Payload"),
        ("194", "Append"),
        ("631", "LoseAppendReply"),
    ] {
        let batch = replay(seed);
        assert_eq!(batch["injected"], json!({step: 1}));
        assert_eq!(batch["stopped"], 1);
    }
}

#[test]
fn replay_in_a_fresh_process() {
    const OUTPUT: &str = "PUMPKIN_TEST_REPLAY";
    let report = run(53, Setup::Complete);
    let trace = format!("{report:?}");
    if let Some(path) = std::env::var_os(OUTPUT) {
        std::fs::File::create_new(path)
            .unwrap()
            .write_all(trace.as_bytes())
            .unwrap();
        return;
    }
    let dir = test_support::TestDir::new();
    let path = dir.path().join("replay");
    let mut command = process::command(std::env::current_exe().unwrap(), Environment::Inherited);
    command
        .args(["--exact", "simulation::replay_in_a_fresh_process"])
        .env(OUTPUT, &path);
    process::run(
        &mut command,
        Run::new(Bound::Within(Duration::from_secs(4)), Echo::Silent),
    )
    .unwrap();
    assert_eq!(trace, std::fs::read_to_string(path).unwrap());
}

fn faulted(model: &Simulated, fault: Fault) -> Result<Simulation, Stopped> {
    model.daemon.arm(fault, 0);
    let report = drive(7, Setup::Complete, model, agent_calls());
    let state = model.daemon.inventory();
    assert_eq!(state.pending_fault(), None, "missed {fault:?}");
    let lost = match fault {
        Fault::After(rpc) => Some(rpc),
        Fault::DelayedTask { .. } => Some(Rpc::CreateTask),
        Fault::DelayedContainer => Some(Rpc::CreateContainer),
        Fault::RejectTask | Fault::ExitAfterStart | Fault::Before(_) => None,
    };
    assert_eq!(state.lost_replies, lost.as_slice(), "{fault:?}");
    assert_eq!(
        state.live_at_lease.get(JUDGE).copied(),
        report.is_ok().then_some(0),
        "{fault:?}"
    );
    report
}

#[test]
fn judge_waits_for_cleanup_even_when_the_agent_create_reply_is_lost() {
    use Fault::{After, Before};
    use Rpc::{CreateContainer, CreateLease, CreateTask, Prepare, StartTask};

    for fault in [
        After(CreateLease),
        Before(Prepare),
        After(Prepare),
        After(CreateContainer),
        After(CreateTask),
        Before(StartTask),
        After(StartTask),
        Fault::RejectTask,
    ] {
        let model = provider();
        let report = faulted(&model, fault).unwrap();
        let WorkEnd::AgentFailed(reason) = &report.outcome.as_ref().unwrap().agents[0].work_end
        else {
            panic!("the injected {fault:?} did not fail the agent");
        };
        let live = model.daemon.inventory();
        assert_clean(&live);
        assert_eq!(report.deleted, [1]);
        if fault == Fault::RejectTask {
            assert!(reason.contains("Unknown"), "{reason}");
            assert_eq!(live.reached[&CreateTask], 2);
            assert_eq!(live.reached[&StartTask], 1);
        }
        // Only a started task needs killing. The judge starts in every case.
        assert_eq!(
            live.reached[&Rpc::KillTask],
            1 + u64::from(fault == After(StartTask)),
            "{fault:?}"
        );
    }
}

fn lost_before(rpc: Rpc) -> Simulated {
    let model = provider();
    let result = faulted(&model, Fault::Before(rpc));
    assert_eq!(
        model.daemon.inventory().reached[&Rpc::CreateLease],
        1,
        "{rpc:?} allowed another sandbox"
    );
    assert!(
        !model
            .daemon
            .inventory()
            .reached
            .contains_key(&Rpc::StartTask)
    );
    assert!(result.is_err(), "{rpc:?} left no receipt");
    model
}

#[test]
fn missing_lease_receipt_blocks_the_judge() {
    let model = lost_before(Rpc::CreateLease);
    assert_clean(&model.daemon.inventory());
}

#[test]
fn missing_container_receipt_blocks_the_judge() {
    lost_before(Rpc::CreateContainer);
}

#[test]
fn missing_task_receipt_keeps_storage_and_blocks_the_judge() {
    let model = lost_before(Rpc::CreateTask);
    let live = model.daemon.inventory();
    assert!(live.containers.contains_key(AGENT));
    assert!(live.snapshots.contains_key(AGENT));
    assert!(live.tasks.is_empty());
    assert!(live.logs.is_empty());
    assert!(live.leases.is_empty());
}

#[test]
fn task_hidden_during_cleanup_is_retained_until_a_later_reap() {
    const LOOKUPS: u32 = 8;
    let model = provider();
    let fault = Fault::DelayedTask {
        invisible: NonZeroU32::new(LOOKUPS).unwrap(),
    };
    assert!(faulted(&model, fault).is_err());
    let run = RunTag::try_from("simulation".to_owned()).unwrap();
    let listed = model.list(&run).unwrap();
    let [id] = listed.as_slice() else {
        panic!("the hidden task's sandbox must be discoverable")
    };
    assert_eq!(id.as_str(), AGENT);
    let ids = std::slice::from_ref(id);
    for _ in 0..=LOOKUPS {
        {
            let live = model.daemon.inventory();
            assert!(live.tasks.contains_key(AGENT));
            assert!(live.containers.contains_key(AGENT));
            assert!(live.snapshots.contains_key(AGENT));
            assert_eq!(live.logs.len(), 1);
            assert!(live.leases.is_empty());
            assert_eq!(live.reached[&Rpc::CreateLease], 1);
        }
        if model.delete(&run, ids).is_ok() {
            break;
        }
    }
    let live = model.daemon.inventory();
    assert_clean(&live);
    assert!(live.reached[&Rpc::GetTask] > u64::from(LOOKUPS));
    assert_eq!(live.reached[&Rpc::DeleteTask], 1);
    assert_eq!(live.reached[&Rpc::DeleteContainer], 1);
}

#[test]
fn container_published_after_negative_lookup_blocks_the_judge() {
    let model = provider();
    let report = faulted(&model, Fault::DelayedContainer);
    let live = model.daemon.inventory();
    assert_eq!(live.published_late, [AGENT]);
    assert!(report.unwrap_err().to_string().contains(AGENT));
    assert_eq!(live.reached[&Rpc::CreateLease], 1);
    assert!(live.containers.contains_key(AGENT));
    assert!(live.snapshots.contains_key(AGENT));
    assert!(live.leases.contains_key(AGENT));
    assert!(!live.reached.contains_key(&Rpc::DeleteContainer));
    drop(live);

    let run = RunTag::try_from("simulation".to_owned()).unwrap();
    let listed = model.list(&run).unwrap();
    assert!(listed.iter().map(provider::SandboxId::as_str).eq([AGENT]));
    model
        .confirm(&run, &listed[0], &json!(containerd::Creation::Container))
        .unwrap();
    model.delete(&run, &listed).unwrap();
    let live = model.daemon.inventory();
    assert_eq!(live.reached[&Rpc::DeleteContainer], 1);
    assert_clean(&live);
}
