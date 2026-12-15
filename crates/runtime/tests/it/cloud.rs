//! Run both Linux command adapters with concurrent launches. The child process
//! reads its own recovery record before the provider can return an ID.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use carrier::attested::Listener;
use carrier::tunnel::Dialer;
use provider::command::{self, Cause, Command, Job, Operations, Output, Pending, Service, Step};
use provider::operation::Time;
use provider::{
    Console, Create, ImageRef, Meeting, Provider, PublishError, Ready, Reservation, Role, RunTag,
    SandboxId, SandboxdRef, Undeleted,
};
use runtime::{DriverUse, Durable, Host, ModelRoutes, Record, Recorded, Run, System, task};
use schema::ir::{Image, Name};
use schema::workflow::{Class, Offers, Workflow};
use serde_json::{Value, json};
use test_support::{TestDir, edge, unrouted};

#[derive(Clone, Copy)]
enum Attempt {
    Assigned,
    Lost,
    MissingProgram,
    Expired,
    WriteFailure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Hidden,
    Visible,
    Saturated,
    Relisted,
    ConflictingClaim,
    ConflictingLookup,
    ConflictDuringShutdown,
    Reused,
    FailWithdrawal,
    FailFinal,
    InterruptConsole,
    FailFill,
    LostFill,
    FailFillDeletion,
}

impl Scenario {
    fn fills(self) -> bool {
        matches!(
            self,
            Self::FailFill | Self::LostFill | Self::FailFillDeletion
        )
    }

    fn assigns_judge(self) -> bool {
        matches!(
            self,
            Self::FailFinal | Self::InterruptConsole | Self::Reused
        )
    }

    fn visible(self) -> bool {
        self.assigns_judge() || matches!(self, Self::Visible | Self::Saturated | Self::Relisted)
    }
}

const RUN: &str = "20261213-120000-00000001";

struct Cloud {
    ready: Ready,
    record: PathBuf,
    attempts: BTreeMap<Name, Attempt>,
    scenario: Scenario,
    deleted: RefCell<BTreeSet<String>>,
    judge: Cell<bool>,
    sync_failed: Cell<bool>,
    judge_recorded: Cell<bool>,
    sync_probe: Cell<bool>,
    completed: RefCell<BTreeSet<Name>>,
    published: RefCell<Option<Value>>,
}

impl Host for Cloud {
    type Clock = <System as Host>::Clock;

    fn start(&self) -> Self::Clock {
        System.start()
    }

    fn sync(&self, file: &fs::File, durable: Durable) -> io::Result<()> {
        let path = self.record.join(ownership::FILE);
        if let Ok(meta) = fs::metadata(&path)
            && file.metadata()?.ino() == meta.ino()
        {
            let snapshot = ownership::Snapshot::read(RUN, fs::File::open(&path)?)?;
            // Only the judge is still running. Setup failure must reuse its durable ID.
            if matches!(
                snapshot.slots.get("jobs/0"),
                Some(ownership::Receipt::Created { delete: None, .. })
            ) {
                assert!(!self.judge_recorded.replace(true));
            }
            match self.scenario {
                Scenario::ConflictDuringShutdown => {
                    let first = snapshot.slots.get("agents/first");
                    if first.and_then(ownership::Receipt::deleted) == Some(true)
                        && !self.sync_probe.replace(true)
                    {
                        return Err(io::Error::other("failed to sync the first deletion"));
                    }
                }
                Scenario::FailWithdrawal => {
                    let expired = snapshot.slots.contains_key("agents/expired");
                    if self.sync_probe.replace(expired) && !expired {
                        return Err(io::Error::other("failed to sync the withdrawal"));
                    }
                }
                _ => {}
            }
            if snapshot.slots.contains_key("agents/blocked") && !self.sync_failed.get() {
                assert!(!self.sync_failed.replace(true));
                return Err(io::Error::other("failed to sync the launch"));
            }
        }
        System.sync(file, durable)
    }
}

impl Provider for Cloud {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, _: &RunTag, _: &[Vec<Role>]) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }

    fn publish_image(&self, image: &Image, _: &dyn Fn() -> bool) -> Result<ImageRef, PublishError> {
        Ok(image.as_str().to_owned().into())
    }

    fn publish_sandboxd(
        &self,
        _: &Path,
        _: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        Ok("/bin/sandboxd".to_owned().into())
    }

    fn assets(&self) -> Option<&dyn provider::Assets> {
        self.scenario.fills().then_some(self)
    }

    fn meeting(&self) -> Meeting<'_> {
        if self.scenario.visible() {
            Meeting::Listen {
                service: self,
                companions: None,
            }
        } else {
            Meeting::Private(self)
        }
    }
}

impl<D, C: 'static> Service<D, C> for Cloud {
    fn operations(&self) -> &dyn Operations {
        self
    }

    fn start(
        &self,
        create: &Create,
        _: D,
        time: Time,
    ) -> Result<Pending<'_, Result<C, String>>, String> {
        let role = &create.role.name;
        let (attempt, slot) = if role == &Name::from_static("final_judge") {
            assert!(time.by >= Duration::from_secs(30));
            assert!(!self.judge.replace(true));
            assert_eq!(*self.deleted.borrow(), expected());
            if self.scenario == Scenario::Reused {
                assert!(self.deleted.borrow_mut().remove("id-agent-0"));
            }
            if !self.scenario.assigns_judge() {
                return Err("stop at judge startup".into());
            }
            (Attempt::Assigned, "jobs/0".into())
        } else {
            // After startup, allow the work deadline, finalize grace and collection.
            assert_eq!(
                create.hard_end.since(create.by),
                Duration::from_secs(18_000 + 60 + 30)
            );
            (self.attempts[role], format!("agents/{role}"))
        };
        let mut command = self.probe(&create.name, time.by);
        match attempt {
            Attempt::MissingProgram => command.program = "/dev/null/not-a-program",
            Attempt::Expired => command.by = Duration::ZERO,
            Attempt::WriteFailure => {
                command.program = "/usr/bin/touch";
                command.arguments = vec![self.record.join("dispatched").into_os_string()];
            }
            Attempt::Assigned | Attempt::Lost => {}
        }
        Ok(Box::new(Launch {
            command: Some(command),
            record: &self.record,
            by: time.by,
            name: create.name.clone(),
            id: if self.scenario == Scenario::ConflictingClaim
                && role == &Name::from_static("second")
                || self.scenario == Scenario::Reused && role == &Name::from_static("final_judge")
            {
                "id-agent-0".into()
            } else {
                format!("id-{}", create.name)
            },
            slot,
            completed: &self.completed,
            attempt,
            success: None,
        }))
    }
}

impl Cloud {
    fn probe(&self, name: &Name, by: Duration) -> Command {
        Command {
            program: "/usr/bin/grep",
            arguments: vec![
                "--fixed-strings".into(),
                "--max-count=1".into(),
                format!("\"launch\":\"{name}\"").into(),
                self.record.join(ownership::FILE).into_os_string(),
            ],
            retain_env: &[],
            env: vec![],
            input: None,
            by,
        }
    }
}

impl provider::Assets for Cloud {
    fn holds(&self, _: &schema::ir::AssetPath) -> Result<(), String> {
        Ok(())
    }

    fn publish_asset<'a>(
        &'a self,
        _: &provider::AssetDigest,
        _: &'a schema::ir::AssetFiles,
        _: &dyn Fn() -> bool,
    ) -> Result<provider::Publication<'a>, PublishError> {
        Ok(provider::Publication::Fill(Box::new(self)))
    }
}

impl provider::Fill for &Cloud {
    fn operations(&self) -> &dyn Operations {
        *self
    }

    fn start(
        &self,
        run: &RunTag,
        name: &Name,
        began: Duration,
    ) -> Pending<'_, Result<provider::AssetRef, String>> {
        assert_eq!(run.as_str(), RUN);
        assert_eq!(name.as_str(), "fill-0");
        let by = began.saturating_add(Duration::from_secs(2));
        Box::new(Launch {
            command: Some(self.probe(name, by)),
            record: &self.record,
            by,
            name: name.clone(),
            id: format!("id-{name}"),
            slot: "fills/0".into(),
            completed: &self.completed,
            success: (self.scenario == Scenario::FailFillDeletion)
                .then(|| "image".to_owned().into()),
            attempt: if self.scenario == Scenario::LostFill {
                Attempt::Lost
            } else {
                Attempt::Assigned
            },
        })
    }

    fn cache(self: Box<Self>, _: &provider::AssetRef) -> Result<(), String> {
        panic!("must not cache a failed fill")
    }
}

struct Launch<'a, C> {
    slot: String,
    completed: &'a RefCell<BTreeSet<Name>>,
    command: Option<Command>,
    record: &'a Path,
    by: Duration,
    name: Name,
    id: String,
    attempt: Attempt,
    success: Option<C>,
}

impl<C> Job<Result<C, String>> for Launch<'_, C> {
    fn step(&mut self, _: Duration, output: Option<Output>) -> Step<Result<C, String>> {
        if let Some(command) = self.command.take() {
            return Step::Run(command);
        }
        if output.is_some()
            && self.completed.borrow().contains(&self.name)
            && let Some(image) = self.success.take()
        {
            assert!(matches!(output, Some(Ok(_))));
            return Step::Done(Ok(image));
        }
        if let (Attempt::Assigned, Some(Err(error))) = (&self.attempt, &output) {
            assert!(self.completed.borrow().contains(&self.name));
            assert!(matches!(error.cause, Cause::Unstarted));
            return Step::Done(Err("startup failed".into()));
        }
        if output.is_some() {
            assert!(self.completed.borrow_mut().insert(self.name.clone()));
        }
        match (self.attempt, output) {
            (Attempt::Expired, Some(Err(error))) => assert!(matches!(error.cause, Cause::Expired)),
            (Attempt::MissingProgram, Some(Err(error))) => {
                assert!(matches!(error.cause, Cause::Unstarted));
            }
            (kind @ (Attempt::Assigned | Attempt::Lost), Some(Ok(bytes))) => {
                let row: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(row[1]["slot"], self.slot);
                assert_eq!(row[1]["receipt"], intent(&self.name));
                if matches!(kind, Attempt::Assigned) {
                    return Step::Claim(self.id.clone().into());
                }
            }
            (Attempt::Assigned, None) => {
                let journal = fs::File::open(self.record.join(ownership::FILE)).unwrap();
                let snapshot = ownership::Snapshot::read(RUN, journal).unwrap();
                assert_eq!(
                    serde_json::to_value(&snapshot.slots[&self.slot]).unwrap(),
                    json!({"state":"created","provider":"cloud","id":self.id})
                );
                return Step::Setup(Command {
                    program: if self.success.is_some() {
                        "/usr/bin/true"
                    } else {
                        "/dev/null/not-a-program"
                    },
                    arguments: Vec::new(),
                    retain_env: &[],
                    env: Vec::new(),
                    input: None,
                    by: self.by,
                });
            }
            _ => panic!("unexpected command outcome"),
        }
        Step::Done(Err("startup failed".into()))
    }
}

fn intent(name: &Name) -> Value {
    json!({"state":"launch","provider":"cloud","launch":name})
}

fn expected() -> BTreeSet<String> {
    BTreeSet::from([
        "id-agent-0".into(),
        "id-agent-1".into(),
        "id-agent-2".into(),
    ])
}

impl Operations for Cloud {
    fn locate(&self, _: &RunTag, name: &Name) -> Pending<'_, Result<SandboxId, String>> {
        if name.as_str() == "fill-0" {
            return command::ready(if self.scenario == Scenario::LostFill {
                Err("still hidden".into())
            } else {
                Ok("id-fill-0".to_owned().into())
            });
        }
        assert_eq!(name, &Name::from_static("agent-2"));
        if matches!(
            self.scenario,
            Scenario::ConflictingLookup | Scenario::ConflictDuringShutdown
        ) {
            assert!(self.deleted.borrow_mut().remove("id-agent-0"));
            return command::ready(Ok("id-agent-0".to_owned().into()));
        }
        let result = (self.scenario.visible() || self.scenario == Scenario::ConflictingClaim)
            .then(|| format!("id-{name}").into())
            .ok_or("still hidden".into());
        command::ready(result)
    }

    fn list(
        &self,
        _: &RunTag,
        which: command::List<'_>,
    ) -> Pending<'_, Result<Vec<SandboxId>, String>> {
        assert!(matches!(which, command::List::Inventory));
        let mut listed = Vec::new();
        if self.scenario == Scenario::Relisted && self.judge.get() {
            for id in ["id-agent-0", "id-agent-1"] {
                assert!(self.deleted.borrow_mut().remove(id));
                listed.push(id.to_owned().into());
            }
            listed.push("id-agent-0".to_owned().into());
        }
        command::ready(Ok(listed))
    }

    fn console(&self, _: &RunTag, id: &SandboxId) -> Pending<'_, Result<Console, String>> {
        if self.scenario == Scenario::InterruptConsole && id.as_str() == "id-job-0" {
            const STALL: &str =
                r#"kill -TERM "$PPID" && exec /usr/bin/tail --pid="$PPID" --follow /dev/null"#;
            return command::call(
                Duration::from_mins(2),
                |by| Command {
                    program: "/bin/sh",
                    arguments: vec!["-c".into(), STALL.into()],
                    retain_env: &[],
                    env: vec![],
                    input: None,
                    by,
                },
                |_| panic!("an interrupted run resumed a console read"),
            );
        }
        command::ready(Err("no console".into()))
    }

    fn delete(&self, _: &RunTag, ids: &[SandboxId]) -> Pending<'_, Result<(), Undeleted>> {
        let mut failed = Vec::new();
        for id in ids {
            if matches!(
                self.scenario,
                Scenario::FailFill | Scenario::FailFillDeletion
            ) {
                assert_eq!(id.as_str(), "id-fill-0");
                failed.push((id.clone(), "fill deletion failed".into()));
                continue;
            }
            if self.scenario == Scenario::InterruptConsole && id.as_str() == "id-job-0" {
                assert!(matches!(
                    rustix::process::waitpid(None, rustix::process::WaitOptions::NOHANG),
                    Err(rustix::io::Errno::CHILD)
                ));
            }
            if self.scenario == Scenario::FailFinal && id.as_str() == "id-job-0" {
                let outcome = self.outcome();
                assert_eq!(outcome["state"], "finished");
                assert_eq!(outcome["cleanup"], "pending");
                assert_eq!(outcome["agents"].as_array().unwrap().len(), 6);
                assert_eq!(outcome["verdict"]["kind"], "no_result");
                let failure = &outcome["verdict"]["failure"];
                assert_eq!(failure["kind"], "error");
                assert!(
                    failure["reason"]
                        .as_str()
                        .unwrap()
                        .contains("startup failed")
                );
                if let Some(previous) = self.published.replace(Some(outcome.clone())) {
                    assert_eq!(previous, outcome);
                }
                failed.push((id.clone(), "judge deletion failed".into()));
                continue;
            }
            if self.scenario == Scenario::ConflictingClaim && id.as_str() == "id-agent-0" {
                self.deleted.borrow_mut().insert(id.as_str().to_owned());
            } else {
                assert!(self.deleted.borrow_mut().insert(id.as_str().to_owned()));
            }
            if self.scenario == Scenario::Relisted
                && self.judge.get()
                && id.as_str() == "id-agent-1"
            {
                failed.push((id.clone(), "repeat deletion failed".to_owned()));
            }
        }
        command::ready(Undeleted::of(failed))
    }
}

impl Cloud {
    fn outcome(&self) -> Value {
        serde_json::from_slice(&fs::read(self.record.join("outcome.json")).unwrap()).unwrap()
    }

    fn check_failed_final(&self) {
        let published = self.published.take().unwrap();
        let outcome = self.outcome();
        assert_eq!(outcome["state"], "finished");
        assert_eq!(outcome["agents"], published["agents"]);
        assert_eq!(outcome["verdict"], published["verdict"]);
        assert_eq!(outcome["cleanup"], "pending");
        assert!(
            outcome["cleanup_error"]
                .as_str()
                .unwrap()
                .contains("judge deletion failed")
        );
    }
}

fn prepare(record: PathBuf, scenario: Scenario) -> (Cloud, Workflow) {
    let mut ir = unrouted();
    if scenario == Scenario::Saturated {
        ir["final"]["timeout_seconds"] = json!(u64::MAX);
    }
    let roles = ir["roles"].as_array_mut().unwrap();
    let mut agent = roles.remove(0);
    let mut attempts = BTreeMap::new();
    for (index, (role, attempt)) in [
        ("first", Attempt::Assigned),
        ("second", Attempt::Assigned),
        ("lost", Attempt::Lost),
        ("expired", Attempt::Expired),
        ("missing", Attempt::MissingProgram),
        ("blocked", Attempt::WriteFailure),
    ]
    .into_iter()
    .enumerate()
    {
        agent["name"] = json!(role);
        roles.insert(index, agent.clone());
        attempts.insert(Name::from_static(role), attempt);
    }
    if scenario.fills() {
        let (path, bytes, digest) = test_support::asset::B;
        roles[0]["assets"] = json!([{"path":"/data", "files":[{
            "path":path, "url":"https://example.invalid/b", "size":bytes.len(), "sha256":format!("sha256:{digest}")
        }]}]);
    }
    let workflow = Workflow::parse(&serde_json::from_value(ir).unwrap()).unwrap();
    let class = Class {
        offers: Offers {
            cpu_millis: 8000.try_into().unwrap(),
            memory_bytes: (1_u64 << 35).try_into().unwrap(),
            gpu: None,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: false,
            assets: scenario.fills(),
        },
        startup_seconds: 30.try_into().unwrap(),
        usd_per_hour: None,
    };
    let cloud = Cloud {
        record,
        ready: Ready {
            classes: BTreeMap::from([(Name::from_static("test"), class)]),
            report: Value::Null,
        },
        scenario,
        attempts,
        deleted: RefCell::default(),
        judge: Cell::new(false),
        sync_failed: Cell::new(false),
        judge_recorded: Cell::new(false),
        sync_probe: Cell::new(false),
        completed: RefCell::default(),
        published: RefCell::default(),
    };
    (cloud, workflow)
}

fn exercise(scenario: Scenario) {
    exercise_in(TestDir::new().path(), scenario);
}

fn exercise_in(runs: &Path, scenario: Scenario) {
    let id = RunTag::try_from(RUN.to_owned()).unwrap();
    let (cloud, workflow) = prepare(runs.join(id.as_str()), scenario);
    let prices = BTreeMap::new();
    let models = ModelRoutes {
        servings: &workflow.by_role(|_| Ok::<_, ()>(vec![])).unwrap(),
        budgets: runtime::budgets(&workflow, &prices).unwrap(),
    };
    let offered = BTreeMap::from([(Name::from_static("cloud"), &cloud as &dyn Provider)]);
    let (placed, providers) = placement::place(workflow, offered, |p| {
        placement::Offer::declared(&p.ready().classes)
    })
    .unwrap();
    let sources = task::Sources::default();
    let recorded = Recorded {
        args: &[],
        prices: &prices,
        sources: sources.texts(),
    };
    let run = Run::prepare(&cloud, placed, providers, runs, id, models, recorded).unwrap();
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
        .try_into()
        .unwrap();
    let result = run.execute(
        Path::new("/bin/sandboxd"),
        Some(Listener::bind(&address).unwrap()),
        &Dialer::new(edge::client()),
        &task::Bodies::new(&sources, &lang::Args::parse([]).unwrap()).unwrap(),
        || Ok(()),
        || DriverUse {
            cpu: None,
            children_cpu: None,
            peak_memory_bytes: None,
            job: None,
        },
    );
    assert_eq!(cloud.judge.get(), scenario.visible(), "{result:?}");
    check_result(&cloud, result);
    if scenario.fills() {
        check_fill(cloud);
        return;
    }
    check_records(cloud);
}

fn check_result(cloud: &Cloud, result: Result<decision::Outcome, runtime::Stopped>) {
    let scenario = cloud.scenario;
    match scenario {
        Scenario::FailFillDeletion => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("fill deletion failed"), "{error}");
            assert!(!error.contains("startup failed"), "{error}");
        }
        Scenario::FailFill | Scenario::LostFill => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("startup failed"), "{error}");
            let reason = if scenario == Scenario::FailFill {
                "fill deletion failed"
            } else {
                "still hidden"
            };
            assert!(error.contains(reason), "{error}");
        }
        Scenario::InterruptConsole => {
            assert_eq!(
                result.unwrap_err(),
                runtime::Stopped::Interrupted(runtime::Signal::Term)
            );
        }
        Scenario::FailFinal => {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("judge deletion failed")
            );
            cloud.check_failed_final();
        }
        Scenario::Visible | Scenario::Saturated => assert_eq!(
            result.unwrap().result,
            Err(decision::Failure::Error("stop at judge startup".into()))
        ),
        Scenario::Relisted => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("repeat deletion failed"), "{error}");
            check_relisted(cloud);
        }
        Scenario::Reused => {
            assert!(
                matches!(result.unwrap().result, Err(decision::Failure::Error(why)) if why.contains("startup failed"))
            );
            assert!(Record::open(&cloud.record).unwrap().ended_clean().unwrap());
        }
        Scenario::ConflictingClaim
        | Scenario::ConflictingLookup
        | Scenario::ConflictDuringShutdown => {
            check_conflict(cloud, &result.unwrap_err().to_string());
        }
        Scenario::FailWithdrawal => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("failed to sync the withdrawal"), "{error}");
        }
        Scenario::Hidden => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("still hidden"), "{error}");
        }
    }
}

fn check_conflict(cloud: &Cloud, error: &str) {
    if cloud.scenario == Scenario::ConflictDuringShutdown {
        assert!(
            error.contains("failed to sync the first deletion"),
            "{error}"
        );
    }
    assert!(
        error.contains("assigned sandbox ID `id-agent-0` to both"),
        "{error}"
    );
    assert_eq!(cloud.outcome()["state"], "failed");
    assert!(Record::open(&cloud.record).unwrap().settled_copy().unwrap());
}

fn check_relisted(cloud: &Cloud) {
    let log = fs::read_to_string(cloud.record.join("log.jsonl")).unwrap();
    let event = json!({
        "kind":"sandbox_deleted", "provider":"cloud",
        "sandbox":"agent-0", "id":"id-agent-0"
    });
    assert_eq!(
        log.lines()
            .filter(|line| { serde_json::from_str::<Value>(line).unwrap()["event"] == event })
            .count(),
        2
    );
}

fn check_fill(mut cloud: Cloud) {
    let record = Record::open(&cloud.record).unwrap();
    assert!(!record.settled_copy().unwrap());
    assert!(!cloud.record.join("log.jsonl").exists());
    assert_eq!(
        *cloud.completed.borrow(),
        BTreeSet::from([Name::from_static("fill-0")])
    );
    let file = fs::File::open(cloud.record.join(ownership::FILE)).unwrap();
    let snapshot = ownership::Snapshot::read(RUN, file).unwrap();
    assert_eq!(snapshot.slots.len(), 1);
    let expected = if cloud.scenario == Scenario::LostFill {
        intent(&Name::from_static("fill-0"))
    } else {
        json!({"state":"created","provider":"cloud","id":"id-fill-0","delete":{"state":"failed"}})
    };
    assert_eq!(
        serde_json::to_value(&snapshot.slots["fills/0"]).unwrap(),
        expected
    );
    cloud.scenario = Scenario::Visible;
    let service = provider::command::reaper(cloud);
    let on = Name::from_static("cloud");
    let reap = || record.reap(&[(&on, &service)]).unwrap();
    let reaped = reap();
    assert_eq!(reaped.failed, None);
    assert_eq!(
        reaped.sandboxes,
        [(on.clone(), vec![SandboxId::from("id-fill-0".to_owned())])]
    );
    assert!(record.settled_copy().unwrap());
    let repeated = reap();
    assert_eq!(repeated.failed, None);
    assert_eq!(repeated.sandboxes, Vec::new());
}

#[test]
fn failed_fills_survive_empty_inventory_before_the_first_role() {
    exercise(Scenario::FailFill);
    exercise(Scenario::LostFill);
    exercise(Scenario::FailFillDeletion);
}

fn check_records(mut cloud: Cloud) {
    assert!(cloud.sync_failed.get());
    let judge = usize::from(cloud.scenario.assigns_judge());
    assert_eq!(cloud.judge_recorded.get(), cloud.scenario.assigns_judge());
    assert_eq!(cloud.completed.borrow().len(), 5 + judge);
    assert!(!cloud.record.join("dispatched").exists());
    let mut deleted = expected();
    if cloud.scenario == Scenario::InterruptConsole {
        deleted.insert("id-job-0".into());
    }
    let conflict = match cloud.scenario {
        Scenario::ConflictingClaim => Some(1),
        Scenario::ConflictingLookup | Scenario::ConflictDuringShutdown => Some(2),
        _ => None,
    };
    if let Some(index) = conflict {
        assert!(deleted.remove(&format!("id-agent-{index}")));
    } else if !cloud.scenario.visible() {
        deleted.remove("id-agent-2");
    }
    assert_eq!(*cloud.deleted.borrow(), deleted);
    let file = fs::File::open(cloud.record.join(ownership::FILE)).unwrap();
    let slots = ownership::Snapshot::read(RUN, file).unwrap().slots;
    assert_eq!(slots.len(), 3 + judge);
    if cloud.scenario == Scenario::FailFinal {
        assert_eq!(
            serde_json::to_value(&slots["jobs/0"]).unwrap(),
            json!({"state":"created","provider":"cloud","id":"id-job-0","delete":{"state":"failed"}})
        );
    }
    for (index, role) in ["first", "second", "lost"].into_iter().enumerate() {
        let id = if conflict == Some(index) {
            "id-agent-0".to_owned()
        } else {
            format!("id-agent-{index}")
        };
        let expected = if cloud.scenario == Scenario::Relisted && index == 1 {
            json!({"state":"created","provider":"cloud","id":id,"delete":{"state":"failed"}})
        } else if deleted.contains(&id) {
            json!({"state":"created","provider":"cloud","id":id,"delete":{"state":"deleted"}})
        } else {
            intent(&Name::from_static("agent-2"))
        };
        assert_eq!(
            serde_json::to_value(&slots[&format!("agents/{role}")]).unwrap(),
            expected
        );
    }
    if !cloud.scenario.visible() && conflict.is_none() {
        let record = Record::open(&cloud.record).unwrap();
        cloud.scenario = Scenario::Visible;
        let service = provider::command::reaper(cloud);
        let provider = Name::from_static("cloud");
        let reap = || record.reap(&[(&provider, &service)]).unwrap();
        let released = reap();
        assert_eq!(released.failed, None);
        assert_eq!(
            released.sandboxes,
            [(
                provider.clone(),
                vec![SandboxId::from("id-agent-2".to_owned())]
            )]
        );
        let repeated = reap();
        assert_eq!(repeated.failed, None);
        assert_eq!(repeated.sandboxes, Vec::new());
    }
}

#[test]
fn conflicting_sandbox_ids_stop_judging_and_still_require_deletion() {
    exercise(Scenario::ConflictingClaim);
    exercise(Scenario::ConflictingLookup);
}

#[test]
fn a_conflict_found_in_the_last_sweep_still_releases_the_located_id() {
    exercise(Scenario::ConflictDuringShutdown);
}

#[test]
fn a_judge_can_reuse_an_id_released_before_its_launch() {
    exercise(Scenario::Reused);
}

#[test]
fn an_empty_listing_cannot_clear_an_uncertain_private_launch() {
    exercise(Scenario::Hidden);
}

#[test]
fn a_resolved_listening_launch_permits_one_judge_after_deletion() {
    exercise(Scenario::Visible);
}

#[test]
fn a_saturated_final_timeout_preserves_work_and_judge_startup() {
    exercise(Scenario::Saturated);
}

#[test]
fn a_failed_withdrawal_sync_does_not_trigger_lookup_of_an_unsent_launch() {
    exercise(Scenario::FailWithdrawal);
}

#[test]
fn a_stale_listing_keeps_the_sandbox_name_and_updates_the_receipt() {
    exercise(Scenario::Relisted);
}

#[test]
fn a_failed_judge_start_is_published_before_deletion() {
    exercise(Scenario::FailFinal);
}

#[test]
fn interruption_reaps_a_stalled_console_before_cleanup() {
    use stdx::process::{self, Bound, Echo, Environment};
    // Keep the signal and the check for unreaped children local to this run.
    const CHILD: &str = "PUMPKIN_TEST_INTERRUPT_CONSOLE";
    if let Some(runs) = std::env::var_os(CHILD) {
        let _signal = stdx::signal::catch_scoped(&[rustix::process::Signal::TERM]).unwrap();
        exercise_in(Path::new(&runs), Scenario::InterruptConsole);
        return;
    }
    let dir = TestDir::new();
    let mut child = process::command(std::env::current_exe().unwrap(), Environment::Inherited);
    child
        .args([
            "--exact",
            "cloud::interruption_reaps_a_stalled_console_before_cleanup",
        ])
        .env(CHILD, dir.path());
    process::run(
        &mut child,
        process::Run::new(Bound::Within(Duration::from_secs(4)), Echo::Silent),
    )
    .unwrap();
    let record = Record::open(&dir.path().join(RUN)).unwrap();
    assert_eq!(
        record.ending().unwrap(),
        Some(runtime::Ending::Stopped(runtime::Stopped::Interrupted(
            runtime::Signal::Term
        )))
    );
}
