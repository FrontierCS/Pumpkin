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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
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
    Conflict(spawn::Pending),
    ConflictingLookup,
    ConflictDuringShutdown,
    Reused,
    ReusedAfterIntent,
    FailWithdrawal,
    FailFinal,
    FailWork,
    FailedConflict,
    ListedAtDeadline,
    Alias,
    LocalDelete,
    LocalIo,
    InterruptConsole,
    FailFill,
    LostFill,
    FailFillDeletion,
}

impl Scenario {
    fn agents(self) -> Vec<(&'static str, Attempt)> {
        let mut agents = vec![("first", Attempt::Assigned), ("second", Attempt::Assigned)];
        if matches!(self, Self::Conflict(_)) {
            agents.push(("third", Attempt::Assigned));
        } else {
            agents.extend([
                ("lost", Attempt::Lost),
                ("expired", Attempt::Expired),
                ("missing", Attempt::MissingProgram),
                ("blocked", Attempt::WriteFailure),
            ]);
        }
        agents
    }

    fn local(self) -> bool {
        matches!(self, Self::LocalDelete | Self::LocalIo)
    }

    fn fills(self) -> bool {
        matches!(
            self,
            Self::FailFill | Self::LostFill | Self::FailFillDeletion | Self::Relisted
        )
    }

    fn assigns_judge(self) -> bool {
        matches!(
            self,
            Self::FailFinal | Self::InterruptConsole | Self::Reused
        )
    }

    fn delays_second(self) -> bool {
        matches!(self, Self::Visible | Self::ReusedAfterIntent)
    }

    fn delayed(self, receipt: Option<&ownership::Receipt>) -> bool {
        matches!(
            (self, receipt),
            (
                Self::Visible,
                Some(ownership::Receipt::Created { delete: None, .. })
            ) | (
                Self::ReusedAfterIntent,
                Some(ownership::Receipt::Launch { .. })
            )
        )
    }

    fn visible(self) -> bool {
        self.assigns_judge()
            || self.delays_second()
            || matches!(self, Self::Saturated | Self::Relisted)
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
    failed: Cell<bool>,
    safeguard: mpsc::Sender<()>,
    disk: Disk,
    completed: RefCell<BTreeSet<Name>>,
    published: RefCell<Option<Value>>,
}

struct Disk {
    record: PathBuf,
    scenario: Scenario,
    safeguard: Mutex<mpsc::Receiver<()>>,
    spawn: Arc<spawn::Progress>,
    sync_failed: AtomicBool,
    judge_recorded: AtomicBool,
    sync_probe: AtomicBool,
    expired: Arc<AtomicBool>,
    verdict_syncs: AtomicUsize,
    waiting: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

#[derive(Clone)]
struct Clock {
    expired: Arc<AtomicBool>,
    system: <System as Host>::Clock,
    owner: std::thread::ThreadId,
    waiting: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    spawn: Arc<spawn::Progress>,
}

impl stdx::time::Clock for Clock {
    fn now(&self) -> Duration {
        if std::thread::current().id() != self.owner {
            self.spawn.hold();
        } else if let Some(resume) = self.waiting.lock().unwrap().take() {
            resume.send(()).unwrap();
        }
        if self.expired.load(Ordering::Relaxed) {
            return Duration::from_secs(1_000_000);
        }
        self.system.now()
    }

    fn realtime(&self) -> std::time::SystemTime {
        self.system.realtime()
    }

    fn look(&self) -> Option<Duration> {
        Some(Duration::from_millis(15))
    }
}

impl Disk {
    fn hold_verdict_sync(&self, file: &fs::File) -> io::Result<()> {
        let path = match self.verdict_syncs.load(Ordering::Relaxed) {
            0 if self.judge_recorded.load(Ordering::Relaxed) => self.record.join("log.jsonl"),
            1 => self.record.join(".verdict.partial"),
            2 => self.record.clone(),
            _ => return Ok(()),
        };
        if let Ok(meta) = fs::metadata(path)
            && meta.ino() == file.metadata()?.ino()
        {
            // The owner must poll during the decision sync and on both sides of the link.
            let (resume, tick) = mpsc::channel();
            *self.waiting.lock().unwrap() = Some(resume);
            tick.recv_timeout(Duration::from_secs(2)).unwrap();
            self.verdict_syncs.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Host for Disk {
    type Clock = Clock;

    fn start(&self) -> Self::Clock {
        Clock {
            expired: Arc::clone(&self.expired),
            system: System.start(),
            owner: std::thread::current().id(),
            waiting: Arc::clone(&self.waiting),
            spawn: Arc::clone(&self.spawn),
        }
    }

    fn sync(&self, file: &fs::File, durable: Durable) -> io::Result<()> {
        if self.scenario == Scenario::FailFinal {
            self.hold_verdict_sync(file)?;
        }
        let path = self.record.join(ownership::FILE);
        if let Ok(meta) = fs::metadata(&path)
            && file.metadata()?.ino() == meta.ino()
        {
            let snapshot = ownership::Snapshot::read(RUN, fs::File::open(&path)?)?;
            if self.scenario == Scenario::ListedAtDeadline && snapshot.slots.values().any(|slot| matches!(slot,
                ownership::Receipt::Created { id, delete: Some(ownership::Deletion::Failed), .. } if id == "id-before"
            )) {
                self.expired.store(true, Ordering::Relaxed);
            }
            // Only the judge is still running. Setup failure must reuse its durable ID.
            if matches!(
                snapshot.slots.get("jobs/0"),
                Some(ownership::Receipt::Created { delete: None, .. })
            ) {
                assert!(!self.judge_recorded.swap(true, Ordering::Relaxed));
            }
            if self.scenario.delays_second()
                && matches!(
                    snapshot.slots.get("agents/first"),
                    Some(ownership::Receipt::Created { delete: None, .. })
                )
                && !self.sync_probe.swap(true, Ordering::Relaxed)
            {
                self.safeguard
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                System.sync(file, durable)?;
                return fs::write(self.record.join("durable"), b"yes");
            }
            // The first sandbox must finish deletion while the other sync is pending.
            if self.scenario.delayed(snapshot.slots.get("agents/second"))
                && !self.record.join("waiting").exists()
            {
                fs::write(self.record.join("waiting"), [])?;
                self.safeguard
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            match self.scenario {
                Scenario::ConflictDuringShutdown => {
                    let first = snapshot.slots.get("agents/first");
                    if first.and_then(ownership::Receipt::deleted) == Some(true)
                        && !self.sync_probe.swap(true, Ordering::Relaxed)
                    {
                        return Err(io::Error::other("failed to sync the first deletion"));
                    }
                }
                Scenario::FailWithdrawal => {
                    let expired = snapshot.slots.contains_key("agents/expired");
                    if self.sync_probe.swap(expired, Ordering::Relaxed) && !expired {
                        return Err(io::Error::other("failed to sync the withdrawal"));
                    }
                }
                _ => {}
            }
            if snapshot.slots.contains_key("agents/blocked")
                && !self.sync_failed.load(Ordering::Relaxed)
            {
                assert!(!self.sync_failed.swap(true, Ordering::Relaxed));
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
        if self.scenario.local() {
            Meeting::Local(self)
        } else if self.scenario.visible() {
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
            assert_eq!(*self.deleted.borrow(), expected(self.scenario));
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
            id: if matches!(
                self.scenario,
                Scenario::ConflictingClaim | Scenario::Conflict(_) | Scenario::ReusedAfterIntent
            ) && role == &Name::from_static("second")
                || self.scenario == Scenario::Reused && role == &Name::from_static("final_judge")
            {
                "id-agent-0".into()
            } else {
                format!("id-{}", create.name)
            },
            slot,
            completed: &self.completed,
            attempt,
            guard: if let Scenario::Conflict(pending) = self.scenario {
                Guard::Conflict(spawn::Participant::new(self, pending, role))
            } else if self.scenario.delays_second() && role.as_str() == "first" {
                Guard::Install(&self.safeguard)
            } else if self.scenario.delays_second() && role.as_str() == "second" {
                Guard::Second(self)
            } else {
                Guard::None
            },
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
            guard: Guard::None,
            success: matches!(
                self.scenario,
                Scenario::FailFillDeletion | Scenario::Relisted
            )
            .then(|| "image".to_owned().into()),
            attempt: if self.scenario == Scenario::LostFill {
                Attempt::Lost
            } else {
                Attempt::Assigned
            },
        })
    }

    fn cache(self: Box<Self>, _: &provider::AssetRef) -> Result<(), String> {
        assert!(self.scenario == Scenario::Relisted);
        assert!(self.deleted.borrow().contains("id-fill-0"));
        Ok(())
    }
}

enum Guard<'a> {
    None,
    Install(&'a mpsc::Sender<()>),
    Installed(&'a mpsc::Sender<()>),
    Setup,
    Waiting,
    Second(&'a Cloud),
    Conflict(spawn::Participant<'a>),
}

struct Launch<'a, C> {
    guard: Guard<'a>,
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

impl<C> Launch<'_, C> {
    fn waiting(&self) -> bool {
        match &self.guard {
            Guard::Second(_) => !self.record.join("durable").exists(),
            Guard::Conflict(participant) => self.command.is_some() && !participant.prepare(),
            _ => false,
        }
    }

    fn check_id(&self) {
        let journal = fs::File::open(self.record.join(ownership::FILE)).unwrap();
        let mut snapshot = ownership::Follow::default();
        snapshot.advance(RUN, journal).unwrap();
        assert_eq!(
            serde_json::to_value(&snapshot.slots[&self.slot]).unwrap(),
            json!({"state":"created","provider":"cloud","id":self.id})
        );
    }

    fn protect(&mut self, now: Duration, output: Option<Output>) -> Step<Result<C, String>> {
        let command = |program, arguments| Command {
            program,
            arguments,
            retain_env: &[],
            env: Vec::new(),
            input: None,
            by: self.by,
        };
        match self.guard {
            Guard::Install(signal) => {
                assert!(output.is_none());
                self.guard = Guard::Installed(signal);
                Step::Run(command("/usr/bin/true", Vec::new()))
            }
            Guard::Installed(signal) => {
                assert!(matches!(output, Some(Ok(_))));
                signal.send(()).unwrap();
                self.guard = Guard::Setup;
                Step::Setup(command(
                    "/usr/bin/cat",
                    vec![self.record.join("durable").into_os_string()],
                ))
            }
            Guard::Setup | Guard::Waiting => {
                if matches!(self.guard, Guard::Setup) {
                    assert!(matches!(output, Some(Ok(bytes)) if bytes == b"yes"));
                    self.guard = Guard::Waiting;
                }
                if self.record.join("waiting").exists() {
                    Step::Done(Err("startup failed".into()))
                } else {
                    assert!(now < self.by);
                    Step::Sleep(now + Duration::from_millis(1))
                }
            }
            Guard::Conflict(ref participant) => participant.protect(now, output, command),
            Guard::None | Guard::Second(_) => panic!("unexpected safeguard"),
        }
    }
}

impl<C> Job<Result<C, String>> for Launch<'_, C> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<C, String>> {
        if self.waiting() {
            assert!(now < self.by);
            return Step::Sleep(now + Duration::from_millis(1));
        }
        if let Guard::Second(cloud) = self.guard
            && output.is_some()
        {
            if cloud.scenario == Scenario::ReusedAfterIntent {
                assert!(cloud.deleted.borrow_mut().remove(&self.id));
            }
            self.guard = Guard::None;
        }
        if let Some(command) = self.command.take() {
            return Step::Run(command);
        }
        if self.completed.borrow().contains(&self.name)
            && output.is_some()
            && !matches!(self.guard, Guard::Installed(_))
        {
            self.check_id();
        }
        if self.completed.borrow().contains(&self.name) && !matches!(self.guard, Guard::None) {
            return self.protect(now, output);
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

fn expected(scenario: Scenario) -> BTreeSet<String> {
    let mut expected = BTreeSet::from([
        "id-agent-0".into(),
        "id-agent-1".into(),
        "id-agent-2".into(),
    ]);
    if scenario == Scenario::Relisted {
        expected.insert("id-before".into());
        expected.insert("id-fill-0".into());
    }
    if scenario == Scenario::ReusedAfterIntent {
        assert!(expected.remove("id-agent-1"));
    }
    expected
}

struct Release<'a>(&'a Cloud);

impl Job<Result<(), Undeleted>> for Release<'_> {
    fn step(&mut self, _: Duration, _: Option<Output>) -> Step<Result<(), Undeleted>> {
        assert!(self.0.deleted.borrow_mut().insert("id-agent-0".to_owned()));
        self.0.safeguard.send(()).unwrap();
        Step::Done(Ok(()))
    }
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
        if self.scenario == Scenario::FailedConflict {
            assert!(self.failed.get());
            return command::ready(Ok("id-agent-0".to_owned().into()));
        }
        if self.scenario == Scenario::Hidden {
            assert!(
                !self.failed.replace(true),
                "repeated the failed work lookup"
            );
        }
        let result = (self.scenario.visible()
            || matches!(
                self.scenario,
                Scenario::ConflictingClaim
                    | Scenario::FailWork
                    | Scenario::ListedAtDeadline
                    | Scenario::Alias
            ))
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
        if self.scenario == Scenario::Relisted {
            listed.push("id-before".to_owned().into());
            listed.push("id-fill-0".to_owned().into());
            if self.judge.get() {
                for id in [
                    "id-agent-0",
                    "id-agent-1",
                    "id-agent-0",
                    "id-late",
                    "id-late",
                ] {
                    listed.push(id.to_owned().into());
                }
            }
        } else if self.scenario == Scenario::ListedAtDeadline {
            listed.extend(["id-before", "id-before"].map(|id| SandboxId::from(id.to_owned())));
        } else if self.scenario == Scenario::Alias {
            listed.push("id-agent-0".to_owned().into());
        } else if self.scenario == Scenario::FailFinal && self.judge.get() {
            listed.push("id-job-0".to_owned().into());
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
            if self.scenario.delays_second()
                && id.as_str() == "id-agent-0"
                && (self.scenario != Scenario::ReusedAfterIntent
                    || !self
                        .completed
                        .borrow()
                        .contains(&Name::from_static("agent-1")))
            {
                assert!(self.record.join("waiting").exists());
                assert_eq!(ids.len(), 1);
                return Box::new(Release(self));
            }
            if self.scenario == Scenario::InterruptConsole && id.as_str() == "id-job-0" {
                assert!(matches!(
                    rustix::process::waitpid(None, rustix::process::WaitOptions::NOHANG),
                    Err(rustix::io::Errno::CHILD)
                ));
            }
            if self.scenario == Scenario::FailFinal && id.as_str() == "id-job-0" {
                self.check_publication();
                failed.push((id.clone(), "judge deletion failed".into()));
                continue;
            }
            if matches!(
                (self.scenario, id.as_str()),
                (Scenario::FailWork, "id-agent-2")
                    | (Scenario::FailedConflict | Scenario::Alias, "id-agent-0")
                    | (Scenario::ListedAtDeadline, "id-before")
            ) {
                if self.scenario == Scenario::ListedAtDeadline {
                    self.listed_before_delete(id);
                }
                assert!(!self.failed.replace(true), "retried work deletion");
                failed.push((id.clone(), "work deletion failed".into()));
                continue;
            }
            if self.scenario == Scenario::ConflictingClaim && id.as_str() == "id-agent-0" {
                self.deleted.borrow_mut().insert(id.as_str().to_owned());
            } else {
                assert!(self.deleted.borrow_mut().insert(id.as_str().to_owned()));
            }
        }
        command::ready(Undeleted::of(failed))
    }
}

impl Cloud {
    fn outcome(&self) -> Value {
        serde_json::from_slice(&fs::read(self.record.join("outcome.json")).unwrap()).unwrap()
    }

    fn listed_before_delete(&self, sandbox: &SandboxId) {
        let file = fs::File::open(self.record.join(ownership::FILE)).unwrap();
        let snapshot = ownership::Snapshot::read(RUN, file).unwrap();
        assert!(snapshot.slots.values().any(|entry| matches!(entry,
            ownership::Receipt::Created { id, provider, delete: None }
            if id == sandbox.as_str() && provider.as_str() == "cloud"
        )));
    }

    fn check_publication(&self) {
        assert_eq!(self.disk.verdict_syncs.load(Ordering::Relaxed), 3);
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
        assert!(
            self.published.replace(Some(outcome)).is_none(),
            "retried judge deletion"
        );
    }

    fn check_failed_final(&self, error: &runtime::Stopped) {
        assert!(error.to_string().contains("judge deletion failed"));
        let published = self.published.take().unwrap();
        let outcome = self.outcome();
        assert_eq!(outcome["state"], "finished");
        assert_eq!(outcome["agents"], published["agents"]);
        assert_eq!(outcome["verdict"], published["verdict"]);
        assert_eq!(outcome["cleanup"], "pending");
        let error = outcome["cleanup_error"].as_str().unwrap();
        assert!(error.contains("judge deletion failed"));
        assert!(
            error.contains("id-job-0") && error.contains("cloud"),
            "{error}"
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
    for (index, (role, attempt)) in scenario.agents().into_iter().enumerate() {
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
            trusted: false,
        },
        startup_seconds: 30.try_into().unwrap(),
        usd_per_hour: None,
    };
    let (safeguard, saved) = mpsc::channel();
    let cloud = Cloud {
        safeguard,
        disk: Disk {
            record: record.clone(),
            scenario,
            safeguard: Mutex::new(saved),
            spawn: Arc::default(),
            sync_failed: AtomicBool::default(),
            judge_recorded: AtomicBool::default(),
            sync_probe: AtomicBool::default(),
            expired: Arc::default(),
            verdict_syncs: AtomicUsize::default(),
            waiting: Arc::default(),
        },
        record,
        ready: Ready {
            classes: BTreeMap::from([(Name::from_static("test"), class)]),
            report: Value::Null,
        },
        scenario,
        attempts,
        deleted: RefCell::default(),
        judge: Cell::new(false),
        failed: Cell::new(false),
        completed: RefCell::default(),
        published: RefCell::default(),
    };
    (cloud, workflow)
}

fn exercise(scenario: Scenario) {
    exercise_in(TestDir::new().path(), scenario);
}

fn place(
    cloud: &Cloud,
    workflow: Workflow,
) -> (placement::Placed, placement::ByProvider<&dyn Provider>) {
    let classes = &cloud.ready.classes;
    let mut offered = BTreeMap::from([(Name::from_static("cloud"), classes.clone())]);
    if cloud.scenario == Scenario::Alias {
        let mut small = classes.clone();
        small.values_mut().next().unwrap().offers.memory_bytes = (1u64 << 31).try_into().unwrap();
        offered.insert(Name::from_static("alias"), small);
    }
    let (placed, providers) =
        placement::place(workflow, offered, placement::Offer::declared).unwrap();
    assert_eq!(
        providers.iter().count(),
        1 + usize::from(cloud.scenario == Scenario::Alias)
    );
    (placed, providers.map(|_| cloud as &dyn Provider))
}

fn exercise_in(runs: &Path, scenario: Scenario) {
    let id = RunTag::try_from(RUN.to_owned()).unwrap();
    let (cloud, workflow) = prepare(runs.join(id.as_str()), scenario);
    let prices = BTreeMap::new();
    let models = ModelRoutes {
        servings: &workflow.by_role(|_| Ok::<_, ()>(vec![])).unwrap(),
        budgets: runtime::budgets(&workflow, &prices).unwrap(),
    };
    let (placed, providers) = place(&cloud, workflow);
    let sources = task::Sources::default();
    let recorded = Recorded {
        args: &[],
        prices: &prices,
        sources: sources.texts(),
    };
    let run = Run::prepare(&cloud.disk, placed, providers, runs, id, models, recorded).unwrap();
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
    if let Scenario::Conflict(pending) = scenario {
        spawn::check(&cloud, pending);
        return;
    }
    if scenario.delays_second() {
        assert!(cloud.disk.sync_probe.load(Ordering::Relaxed));
        assert!(cloud.record.join("durable").exists());
        assert!(cloud.record.join("waiting").exists());
    }
    if scenario.fills() && scenario != Scenario::Relisted {
        check_fill(cloud);
        return;
    }
    if scenario.local() {
        local::check(cloud);
        return;
    }
    check_records(&cloud);
    match scenario {
        Scenario::FailFinal => check_manual(cloud, "id-job-0"),
        Scenario::FailedConflict | Scenario::Alias => check_manual(cloud, "id-agent-0"),
        Scenario::ListedAtDeadline => check_manual(cloud, "id-before"),
        Scenario::Hidden | Scenario::FailWithdrawal | Scenario::FailWork => {
            check_manual(cloud, "id-agent-2");
        }
        _ => {}
    }
}

fn check_result(cloud: &Cloud, result: Result<decision::Outcome, runtime::Stopped>) {
    let scenario = cloud.scenario;
    match scenario {
        Scenario::FailFillDeletion => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("fill deletion failed"), "{error}");
            assert!(
                error.contains("id-fill-0") && error.contains("cloud"),
                "{error}"
            );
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
        Scenario::FailFinal => cloud.check_failed_final(&result.unwrap_err()),
        Scenario::Visible
        | Scenario::Saturated
        | Scenario::ReusedAfterIntent
        | Scenario::Relisted => {
            assert_eq!(
                result.unwrap().result,
                Err(decision::Failure::Error("stop at judge startup".into()))
            );
        }
        Scenario::FailWork
        | Scenario::FailedConflict
        | Scenario::ListedAtDeadline
        | Scenario::Alias
        | Scenario::LocalDelete
        | Scenario::LocalIo => {
            check_failed_delete(cloud, &result.unwrap_err().to_string());
        }
        Scenario::Reused => {
            assert!(
                matches!(result.unwrap().result, Err(decision::Failure::Error(why)) if why.contains("startup failed"))
            );
            assert!(Record::open(&cloud.record).unwrap().settled_copy().unwrap());
        }
        Scenario::ConflictingClaim
        | Scenario::Conflict(_)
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

fn check_failed_delete(cloud: &Cloud, error: &str) {
    assert!(cloud.failed.get() && !cloud.judge.get());
    assert!(error.contains("cloud"), "{error}");
    if cloud.scenario.local() {
        assert!(
            error.contains("daemon offline") && error.contains("id-agent-0"),
            "{error}"
        );
        return;
    }
    assert!(error.contains("work deletion failed"), "{error}");
    let id = match cloud.scenario {
        Scenario::ListedAtDeadline => {
            assert!(cloud.disk.expired.load(Ordering::Relaxed));
            "id-before"
        }
        Scenario::Alias => "id-agent-0",
        Scenario::FailedConflict => "assigned sandbox ID `id-agent-0` to both",
        _ => "id-agent-2",
    };
    assert!(error.contains(id), "{error}");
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
        1
    );
}

fn check_fill(cloud: Cloud) {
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
    check_manual(cloud, "id-fill-0");
}

#[test]
fn failed_fills_survive_empty_inventory_before_the_first_role() {
    exercise(Scenario::FailFill);
    exercise(Scenario::LostFill);
    exercise(Scenario::FailFillDeletion);
}

fn check_records(cloud: &Cloud) {
    assert!(cloud.disk.sync_failed.load(Ordering::Relaxed));
    let judge = cloud.scenario.assigns_judge();
    assert_eq!(cloud.disk.judge_recorded.load(Ordering::Relaxed), judge);
    let judge = usize::from(judge);
    assert_eq!(
        cloud.completed.borrow().len(),
        5 + judge + usize::from(cloud.scenario == Scenario::Relisted)
    );
    assert!(!cloud.record.join("dispatched").exists());
    let mut deleted = expected(cloud.scenario);
    if cloud.scenario == Scenario::InterruptConsole {
        deleted.insert("id-job-0".into());
    }
    if cloud.scenario == Scenario::Relisted {
        check_relisted(cloud);
        deleted.insert("id-late".into());
    }
    let conflict = match cloud.scenario {
        Scenario::ConflictingClaim => Some(1),
        Scenario::ConflictingLookup
        | Scenario::ConflictDuringShutdown
        | Scenario::FailedConflict => Some(2),
        _ => None,
    };
    if let Some(index) = conflict {
        assert!(deleted.remove(&format!("id-agent-{index}")));
    } else if !cloud.scenario.visible()
        && !matches!(cloud.scenario, Scenario::Alias | Scenario::ListedAtDeadline)
    {
        deleted.remove("id-agent-2");
    }
    if matches!(cloud.scenario, Scenario::FailedConflict | Scenario::Alias) {
        assert!(deleted.remove("id-agent-0"));
    }
    assert_eq!(*cloud.deleted.borrow(), deleted);
    let file = fs::File::open(cloud.record.join(ownership::FILE)).unwrap();
    let slots = ownership::Snapshot::read(RUN, file).unwrap().slots;
    check_discoveries(cloud, &slots, 3 + judge);
    if cloud.scenario == Scenario::FailFinal {
        assert_eq!(
            serde_json::to_value(&slots["jobs/0"]).unwrap(),
            json!({"state":"created","provider":"cloud","id":"id-job-0","delete":{"state":"failed"}})
        );
    }
    for (index, role) in ["first", "second", "lost"].into_iter().enumerate() {
        let id = if conflict == Some(index)
            || (cloud.scenario == Scenario::ReusedAfterIntent && index == 1)
        {
            "id-agent-0".to_owned()
        } else {
            format!("id-agent-{index}")
        };
        let expected = if matches!(
            (cloud.scenario, index),
            (Scenario::FailWork, 2) | (Scenario::FailedConflict | Scenario::Alias, 0)
        ) {
            json!({"state":"created","provider":"cloud","id":id,"delete":{"state":"failed"}})
        } else if cloud.scenario == Scenario::FailedConflict && index == 2 {
            json!({"state":"created","provider":"cloud","id":id})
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
}

fn check_discoveries(cloud: &Cloud, slots: &BTreeMap<String, ownership::Receipt>, ordinary: usize) {
    let mut expected = match cloud.scenario {
        Scenario::Relisted => {
            assert_eq!(slots["fills/0"].deleted(), Some(true));
            BTreeMap::from([("id-before", true), ("id-late", true)])
        }
        Scenario::ListedAtDeadline => BTreeMap::from([("id-before", false)]),
        _ => BTreeMap::new(),
    };
    let alias = cloud.scenario == Scenario::Alias;
    if alias {
        assert!(slots.values().any(|slot| matches!(slot,
            ownership::Receipt::Created { provider, id, delete: None }
                if provider.as_str() == "alias" && id == "id-agent-0")));
    }
    assert_eq!(
        slots.len(),
        ordinary
            + expected.len()
            + usize::from(alias)
            + usize::from(cloud.scenario == Scenario::Relisted)
    );
    for (slot, entry) in slots {
        if let ownership::Receipt::Created {
            provider,
            id,
            delete: Some(deleted),
        } = entry
            && let Some(removed) = expected.remove(id.as_str())
        {
            assert_eq!(provider.as_str(), "cloud");
            assert_eq!(*deleted == ownership::Deletion::Deleted, removed, "{slot}");
        }
    }
    assert_eq!(expected, BTreeMap::new());
}

fn check_manual(mut cloud: Cloud, id: &str) {
    let record = Record::open(&cloud.record).unwrap();
    let mut expected = cloud.outcome();
    let path = cloud.record.join("outcome.json");
    assert!(!record.settled_copy().unwrap());
    assert_eq!(
        Record::remove(&cloud.record, || Ok(true), |_| ()).unwrap(),
        None
    );
    let alias = (cloud.scenario == Scenario::Alias).then(|| {
        let (other, _) = prepare(cloud.record.clone(), Scenario::Saturated);
        provider::command::reaper(other)
    });
    cloud.scenario = Scenario::Saturated;
    let service = provider::command::reaper(cloud);
    let names = [Name::from_static("cloud"), Name::from_static("alias")];
    let mut services: Vec<(&Name, &dyn provider::Sweep)> = vec![(&names[0], &service)];
    if let Some(other) = &alias {
        services.push((&names[1], other));
    }
    let reap = || record.reap(&services).unwrap();
    let released = reap();
    assert_eq!(released.failed, None);
    assert_eq!(released.sandboxes.len(), services.len());
    for ((name, ids), (provider, _)) in released.sandboxes.iter().zip(&services) {
        assert_eq!(name, *provider);
        assert!(ids.iter().map(SandboxId::as_str).eq([id]));
    }
    assert!(record.settled_copy().unwrap());
    expected.as_object_mut().unwrap().remove("cleanup");
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved, expected);
    let repeated = reap();
    assert_eq!(repeated.failed, None);
    assert_eq!(repeated.sandboxes, Vec::new());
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
fn a_launch_can_reuse_an_id_released_while_saving_its_intent() {
    exercise(Scenario::ReusedAfterIntent);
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
fn a_failed_setup_can_release_its_id_during_another_allocation_sync() {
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
fn a_stale_listing_preserves_prior_receipts_and_releases_new_ids() {
    exercise(Scenario::Relisted);
}

#[test]
fn a_listed_id_survives_a_failed_release_at_the_hard_end() {
    exercise(Scenario::ListedAtDeadline);
}

#[test]
fn a_listing_by_another_provider_name_cannot_repeat_a_delete() {
    exercise(Scenario::Alias);
}

mod local;
mod spawn;

#[test]
fn a_failed_work_deletion_waits_for_manual_reap() {
    exercise(Scenario::FailWork);
}

#[test]
fn a_late_claim_cannot_retry_an_unconfirmed_deletion() {
    exercise(Scenario::FailedConflict);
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
