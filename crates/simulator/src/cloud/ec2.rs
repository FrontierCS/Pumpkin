use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use provider::command::{Cause, Command, Failure};
use provider::simulation::{Backend, Peer, PrivatePeer, Reply};
use provider::{
    AssetDigest, Assets, ImageRef, Publication, PublishError, SandboxId, SandboxdRef, Simulated,
};
use schema::ir::{AbsolutePath, AssetFiles, AssetPath, Image, Name, Sha256Digest};
use schema::sandbox::Attestation;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use stdx::time::Virtual;

use super::{
    Allocation, Batch, COMMIT, Case, Change, Cloud, Effect, Effects, End, Fault, Lookup, REPLY,
    Stats, Visibility,
};
use crate::task::Task;

pub(super) const REGION: &str = "us-west-1";
const ACCOUNT: &str = "123456789012";
const FOREIGN: &str = "i-00000000";
const FIRST: &str = "i-00000001";

pub(super) fn settings() -> ec2::Settings {
    envelope(REGION, 40960)
}

pub(super) fn envelope(region: &str, memory_mib: u64) -> ec2::Settings {
    serde_json::from_value(json!({
        "region": region,
        "images": {"registry": "aws", "roles": "pumpkin/roles", "sandboxd": "pumpkin/sandboxd"},
        "timer": {"group": "pumpkin", "role_arn": format!("arn:aws:iam::{ACCOUNT}:role/timer")},
        "classes": {"container": {
            "template": "lt-0123456789abcdef0", "version": 1, "vcpus": 8, "memory_mib": memory_mib,
            "startup_seconds": 10
        }}
    }))
    .unwrap()
}

pub(super) fn run(
    cloud: Cloud,
    case: &Case,
    task: &Task,
    bodies: &runtime::task::Bodies<'_>,
    batch: &mut Batch,
    interrupted: usize,
) -> (runtime::Simulation, Stats) {
    let mut aws = Aws::new(cloud, task);
    let retry = case.asset && case.fault.is_none() && cloud.fault == Fault::Clean;
    if retry {
        let cancelled = Case {
            fault: Some(runtime::SimulationFault::InterruptAsset),
            ..case.clone()
        };
        let mut first = Aws::new(cloud, task);
        let report = cancelled.simulate(task, bodies, &crate::task::single(&first));
        crate::record::log(&report, cancelled.fault);
        let state = first.state.get_mut();
        assert!(
            state.assets.is_empty() && state.instances.is_empty() && state.schedules.is_empty()
        );
        assert_eq!(state.commands, 0);
        aws.state.get_mut().assets = std::mem::take(&mut state.assets);
    }
    let report = case.simulate(task, bodies, &crate::task::single(&aws));
    if retry {
        let mut next = Aws::new(cloud, task);
        let cache = &mut aws.state.get_mut().assets;
        assert_eq!(cache.len(), 1);
        next.state.get_mut().assets = std::mem::take(cache);
        let warm = case.simulate(task, bodies, &crate::task::single(&next));
        let stats = next.check(0, &warm);
        cloud.check(&warm, &stats, 0, case);
        crate::record::asset(&warm, false);
        assert_eq!(report.outcome, warm.outcome);
        batch.ec2_asset_retries += 1;
    }
    let stats = aws.check(interrupted, &report);
    (report, stats)
}

pub(super) struct Aws<'w> {
    region: &'static str,
    task: &'w Task,
    service: ec2::Instances,
    clock: Virtual,
    case: Cloud,
    injected: Cell<bool>,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    instances: BTreeMap<String, Instance>,
    effects: Effects<Action>,
    observed: Vec<Effect>,
    assets: BTreeMap<AssetDigest, Cached>,
    schedules: BTreeMap<String, String>,
    scheduled: u64,
    commands: u64,
    delay: Delay,
    lookup: Lookup,
    unknown_tokens: BTreeSet<String>,
}

enum Action {
    Start,
    Arm { schedule: String, at: Duration },
    Fire(String),
    End(End),
    Forget,
}

#[derive(Default, Clone, Copy)]
enum Delay {
    #[default]
    Unused,
    Hidden(Duration),
    Retried,
    Releasing(Duration),
    Released(Duration),
}

impl Delay {
    fn hide(&mut self, now: Duration) -> bool {
        match *self {
            Self::Unused => {
                *self = Self::Hidden(now + Duration::from_secs(5));
                true
            }
            Self::Hidden(at) => {
                assert!(now >= at);
                *self = Self::Retried;
                false
            }
            Self::Retried => false,
            Self::Releasing(_) | Self::Released(_) => unreachable!("setup resumed after cleanup"),
        }
    }

    fn cleanup(&mut self, instance: &Instance, aws: &Aws<'_>) {
        match *self {
            Self::Hidden(at) => {
                assert_eq!(aws.case.fault, Fault::LostDelete);
                assert!(aws.injected.get());
                assert_eq!(instance.owner, "simulation");
                assert!(!instance.terminated());
                *self = Self::Releasing(at);
            }
            Self::Releasing(at) if instance.terminated() => *self = Self::Released(at),
            _ => {}
        }
    }
}

struct Cached {
    image: Image,
    payload: Vec<u8>,
}

enum Guest {
    Requested(Box<ec2_boot::Start>),
    Stalled,
    Running(Vec<containerd::BindMount>),
    Stopping,
    Terminated,
    Forgotten,
}

struct Instance {
    guest: Guest,
    hard_end: Duration,
    console: Option<String>,
    name: Name,
    role: Name,
    owner: String,
    token: String,
    address: IpAddr,
}

impl Instance {
    fn terminated(&self) -> bool {
        matches!(self.guest, Guest::Terminated | Guest::Forgotten)
    }

    fn status(&self, stale: bool) -> &'static str {
        if self.terminated() || (stale && self.name == Name::from_static("agent-0")) {
            "terminated"
        } else if matches!(self.guest, Guest::Stopping) {
            "shutting-down"
        } else {
            "running"
        }
    }

    fn visible(&self) -> bool {
        !matches!(self.guest, Guest::Requested(_) | Guest::Forgotten)
    }
}

// Recovery also looks up durable intents left before dispatch.
fn unstarted_tokens(report: &runtime::Simulation) -> BTreeSet<String> {
    let snapshot = crate::record::inventory(&report.files, "simulation");
    snapshot
        .slots
        .values()
        .filter_map(|slot| {
            let ownership::Receipt::Launch { launch, .. } = slot else {
                return None;
            };
            let digest = Sha256::new_with_prefix(b"simulation\0")
                .chain_update(launch.as_str())
                .finalize();
            Some(
                Sha256Digest::from(<[u8; 32]>::from(digest))
                    .hex()
                    .to_owned(),
            )
        })
        .collect()
}

impl<'w> Aws<'w> {
    fn new(case: Cloud, task: &'w Task) -> Self {
        Self::on(case, task, Virtual::default(), REGION, &settings())
    }

    pub(super) fn on(
        case: Cloud,
        task: &'w Task,
        clock: Virtual,
        region: &'static str,
        settings: &ec2::Settings,
    ) -> Self {
        Self {
            task,
            region,
            service: settings.simulated(ACCOUNT.into(), |bytes, signature| {
                Sha256::digest(bytes).as_slice() == signature
            }),
            clock,
            case,
            injected: Cell::new(false),
            state: RefCell::default(),
        }
    }

    fn inject(&self, fault: Fault) -> bool {
        self.case.fault == fault && !self.injected.replace(true)
    }

    pub(super) fn running(&self, run: &str) -> usize {
        self.state
            .borrow()
            .instances
            .values()
            .filter(|i| i.owner == run && i.visible() && !i.terminated())
            .count()
    }

    pub(super) fn check(self, interrupted: usize, report: &runtime::Simulation) -> Stats {
        let mut state = self.state.into_inner();
        if !state.instances.is_empty() {
            let other = state.instances.remove(FOREIGN).unwrap();
            assert!(!other.terminated());
            assert_eq!(other.name, state.instances[FIRST].name);
        }
        let created = state.instances.len() as u64;
        let deleted = state.instances.values().filter(|i| i.terminated()).count() as u64;
        let injected = self.injected.get();
        assert_eq!(
            state.scheduled + interrupted as u64 + u64::from(self.case.lost_launch()),
            created
        );
        assert_eq!(
            !matches!(state.delay, Delay::Unused),
            matches!(
                self.case.visibility,
                Visibility::DelayedLaunch | Visibility::DelayedDelete
            )
        );
        match state.delay {
            Delay::Unused | Delay::Retried => {}
            Delay::Released(at) => super::cancelled_setup(report, &state.instances[FIRST].name, at),
            Delay::Hidden(_) | Delay::Releasing(_) => {
                unreachable!("the hidden instance was never checked again")
            }
        }
        if !state.unknown_tokens.is_empty() {
            assert_eq!(state.unknown_tokens, unstarted_tokens(report));
        }
        let mut expected = BTreeMap::new();
        if self.case.fault == Fault::LostDelete {
            let snapshot = crate::record::inventory(&report.files, "simulation");
            let held = crate::record::unconfirmed(report, &snapshot);
            assert!(state.instances[held].terminated());
            let schedule = format!("simulation.{held}");
            let error = report.outcome.as_ref().unwrap_err().to_string();
            assert!(error.contains(&format!("pumpkin/{schedule}")), "{error}");
            expected.insert(schedule, held.to_owned());
        }
        assert_eq!(state.schedules, expected);
        Stats {
            effects: state.observed,
            launches: state
                .instances
                .into_iter()
                .map(|(id, instance)| Allocation {
                    run: instance.owner,
                    name: instance.name,
                    role: instance.role,
                    id,
                })
                .collect(),
            deleted,
            live: created - deleted,
            commands: state.commands,
            lookup: state.lookup,
            first_lookup: BTreeMap::new(),
            injected,
        }
    }
}

impl Assets for Aws<'_> {
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        ec2_boot::asset::asset_path(path)
    }

    fn publish_asset<'a>(
        &'a self,
        digest: &AssetDigest,
        files: &'a AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Publication<'a>, PublishError> {
        use std::collections::btree_map::Entry;
        let mut state = self.state.borrow_mut();
        let entry = state.assets.entry(digest.clone());
        let fetched = matches!(entry, Entry::Vacant(_));
        let cached = match entry {
            Entry::Occupied(hit) => hit.into_mut(),
            Entry::Vacant(miss) => {
                let mut payload = Vec::new();
                ec2_boot::asset::pack(files, &mut payload, |file, out| {
                    assert_eq!(file.url.as_str(), "https://assets.invalid/weights");
                    out.extend_from_slice(b"hel");
                    if interrupted() {
                        return Err("asset transfer interrupted".into());
                    }
                    out.extend_from_slice(b"lo\n");
                    Ok(())
                })?;
                let image = crate::registry::digest(&payload);
                miss.insert(Cached { image, payload })
            }
        };
        Ok(Publication::Ready(ec2::published_asset(
            digest,
            &cached.image,
            fetched,
        )))
    }
}

impl Simulated for Aws<'_> {
    fn assets(&self) -> Option<&dyn Assets> {
        Some(self)
    }

    fn backend(&self) -> Backend<'_> {
        Backend::Private {
            service: &self.service,
            peer: self,
        }
    }

    fn clock(&self) -> Virtual {
        self.clock.clone()
    }

    fn advance(&self, now: Duration) -> Option<Duration> {
        self.state.borrow_mut().advance(self, now)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Call {
    RunInstances,
    DescribeInstances,
    TerminateInstances,
    GetConsoleOutput,
    CreateSchedule,
    DeleteSchedule,
}

fn reference(region: &str, image: &Image) -> ImageRef {
    format!("{ACCOUNT}.dkr.ecr.{region}.amazonaws.com/pumpkin/roles@{image}").into()
}

impl Peer for Aws<'_> {
    fn publish_image(&self, image: &Image) -> Result<ImageRef, String> {
        let fault = match self.case.fault {
            Fault::Registry(fault) if self.inject(self.case.fault) => Some(fault),
            _ => None,
        };
        self.task.store.verify(image, fault)?;
        Ok(reference(self.region, image))
    }

    fn sandboxd(&self) -> SandboxdRef {
        let sandboxd = Sha256Digest::from([42; 32]);
        format!(
            "{ACCOUNT}.dkr.ecr.{}.amazonaws.com/pumpkin/sandboxd@{sandboxd}",
            self.region
        )
        .into()
    }

    fn execute(&self, now: Duration, command: &Command) -> Reply {
        assert_eq!(command.program, "aws");
        let args: Vec<_> = command
            .arguments
            .iter()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        let call: Call = serde_json::from_value(args[1].into()).unwrap();
        let late = matches!(call, Call::RunInstances) && self.inject(Fault::LateLaunch);
        let first_list =
            self.case.visibility == Visibility::SlowList && self.state.borrow().lookup.lists == 0;
        let mut delay = REPLY;
        let output = self
            .answer(self.clock.now(), &call, &args, &mut delay)
            .map(|value| value.to_string().into_bytes());
        Reply {
            delay: if late {
                command.by.saturating_sub(now)
            } else if first_list && self.state.borrow().lookup.lists == 1 {
                // Exercise both a stale reply and a listing still pending at the sweep.
                if self.task.placed.workflow().agents().len() == 2 {
                    command.by.saturating_sub(now)
                } else {
                    Duration::from_millis(350)
                }
            } else {
                delay
            },
            output,
        }
    }
}

impl Aws<'_> {
    fn check_boot(&self, name: &str, boot: &ec2_boot::Start, delay: &mut Duration) -> &Name {
        let role = super::role(self.task.placed.workflow(), name);
        match self.case.visibility {
            Visibility::Staggered if role.name != Name::from_static("board") => {
                *delay = Duration::from_secs(1);
            }
            Visibility::LaterStart(duration) if role.name == Name::from_static("alternate") => {
                *delay = duration;
            }
            _ => {}
        }
        assert_eq!(
            boot.role_image,
            reference(self.region, &role.image).as_str()
        );
        assert_eq!(boot.user, role.user);
        assert_eq!(
            schema::ir::Resources::from(boot.resources),
            role.needs.resources()
        );
        assert_eq!(boot.assets.len(), role.assets.len());
        assert_eq!(boot.sandboxd_image, self.sandboxd().as_str());
        assert_eq!(
            boot.gateway,
            std::net::SocketAddrV4::new([10, 1, 1, 1].into(), 1234)
        );
        &role.name
    }

    fn answer(
        &self,
        now: Duration,
        call: &Call,
        args: &[&str],
        delay: &mut Duration,
    ) -> Result<Value, Failure> {
        let arg = |name: &str| args.windows(2).find(|pair| pair[0] == name).unwrap()[1];
        assert_eq!(arg("--region"), self.region);
        match call {
            Call::CreateSchedule | Call::DeleteSchedule => {
                assert_eq!(args[0], "scheduler");
                assert_eq!(arg("--group-name"), "pumpkin");
            }
            _ => assert_eq!(args[0], "ec2"),
        }
        let mut state = self.state.borrow_mut();
        state.commands += 1;
        let lost = || Failure {
            message: format!("lost {} reply", args[1]),
            cause: Cause::Unwatched,
        };
        match call {
            Call::RunInstances => {
                *delay = self.case.visibility.commit().max(REPLY);
                assert_eq!(arg("--instance-initiated-shutdown-behavior"), "terminate");
                let id = state.launch(
                    self,
                    arg("--user-data"),
                    arg("--tag-specifications"),
                    arg("--client-token"),
                    delay,
                );
                if self.inject(Fault::LostLaunch) {
                    return Err(lost());
                }
                Ok(json!({"Instances": [{"InstanceId": id}]}))
            }
            Call::DescribeInstances => {
                assert_eq!(args[2], "--filters");
                Ok(state.describe(self, now, &args[3..]))
            }
            Call::TerminateInstances => {
                state.lookup.check(self.case);
                let id = arg("--instance-ids");
                state.terminate(now, id);
                if self.inject(Fault::LostDelete) {
                    return Err(lost());
                }
                Ok(json!({}))
            }
            Call::GetConsoleOutput => {
                let instance = &state.instances[arg("--instance-id")];
                assert_eq!(instance.owner, "simulation");
                let message = instance.console.as_deref().unwrap_or("started");
                Ok(json!({"Output": format!("{} {message}", ec2_boot::CONSOLE_PREFIX)}))
            }
            Call::CreateSchedule => {
                assert_eq!(arg("--schedule-expression-timezone"), "UTC");
                assert_eq!(arg("--action-after-completion"), "DELETE");
                assert_eq!(arg("--flexible-time-window"), "Mode=OFF");
                state.schedule(
                    now,
                    arg("--name"),
                    arg("--target"),
                    arg("--schedule-expression"),
                );
                Ok(json!({}))
            }
            Call::DeleteSchedule => state.unschedule(arg("--name")),
        }
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "ResourceType",
    rename_all = "lowercase",
    rename_all_fields = "PascalCase"
)]
enum Resource {
    Instance { tags: Vec<Tag> },
    Volume,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Tag {
    key: String,
    value: String,
}

impl State {
    fn terminate(&mut self, now: Duration, id: &str) {
        let instance = self.instances.get_mut(id).unwrap();
        assert_ne!(id, FOREIGN);
        assert!(instance.visible() && !instance.terminated());
        instance.guest = Guest::Stopping;
        self.effects
            .schedule(now + COMMIT, id, Action::End(End::Deleted));
    }

    fn unschedule(&mut self, name: &str) -> Result<Value, Failure> {
        let Some(id) = self.schedules.remove(name) else {
            return Err(Failure {
                message: "schedule not found".into(),
                cause: Cause::Exited {
                    code: Some(254),
                    stderr: br#"{"Code":"ResourceNotFoundException"}"#.to_vec(),
                },
            });
        };
        assert!(self.instances[&id].terminated());
        Ok(json!({}))
    }

    fn boot(&mut self, aws: &Aws<'_>, at: Duration, id: &str) {
        let instance = self.instances.get_mut(id).unwrap();
        let Guest::Requested(boot) = &instance.guest else {
            unreachable!("the instance can boot only once")
        };
        instance.guest = if aws.case.visibility == Visibility::StalledBoot {
            Guest::Stalled
        } else {
            match Self::mounts(&self.assets, boot, aws) {
                Ok(mounts) => {
                    if aws.case.visibility != Visibility::MissedPoweroff {
                        self.effects.schedule(
                            instance.hard_end.max(at),
                            id,
                            Action::End(End::Poweroff),
                        );
                    }
                    Guest::Running(mounts)
                }
                Err(why) => {
                    instance.console = Some(why);
                    self.effects.schedule(
                        at + Duration::from_millis(100),
                        id,
                        Action::End(End::BootFailed),
                    );
                    Guest::Stopping
                }
            }
        };
    }

    fn advance(&mut self, aws: &Aws<'_>, now: Duration) -> Option<Duration> {
        while let Some(Effect { at, id, change }) = self.effects.due(now) {
            let change = match change {
                Action::Start => {
                    self.boot(aws, at, &id);
                    Change::Created
                }
                Action::Arm {
                    schedule,
                    at: minute,
                } => {
                    assert!(!self.schedules.values().any(|target| target == &id));
                    assert!(
                        self.schedules
                            .insert(schedule.clone(), id.clone())
                            .is_none()
                    );
                    self.scheduled += 1;
                    // A target invocation can occur anywhere in the scheduled minute.
                    self.effects.schedule(
                        minute + Duration::from_secs(37),
                        &id,
                        Action::Fire(schedule),
                    );
                    Change::Armed(minute)
                }
                Action::Fire(schedule) => {
                    if let Some(target) = self.schedules.remove(&schedule) {
                        assert_eq!(target, id);
                        self.effects
                            .schedule(at + COMMIT, &id, Action::End(End::Scheduler));
                    }
                    continue;
                }
                Action::End(cause) => {
                    let instance = self.instances.get_mut(&id).unwrap();
                    if instance.terminated() {
                        continue;
                    }
                    instance.guest = Guest::Terminated;
                    if aws.case.visibility == Visibility::Forgotten {
                        self.effects
                            .schedule(at + Duration::from_hours(1), &id, Action::Forget);
                    }
                    Change::Ended(cause)
                }
                Action::Forget => {
                    let instance = self.instances.get_mut(&id).unwrap();
                    assert!(instance.terminated());
                    instance.guest = Guest::Forgotten;
                    Change::Forgotten
                }
            };
            self.observed.push(Effect { at, id, change });
        }
        self.effects.wake()
    }

    fn schedule(&mut self, now: Duration, name: &str, target: &str, expression: &str) {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Target {
            arn: String,
            input: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Input {
            instance_ids: [String; 1],
        }
        let target: Target = serde_json::from_str(target).unwrap();
        assert_eq!(
            target.arn,
            "arn:aws:scheduler:::aws-sdk:ec2:terminateInstances"
        );
        let Input { instance_ids: [id] } = serde_json::from_str(&target.input).unwrap();
        let instance = &self.instances[&id];
        assert!(instance.visible() && !instance.terminated());
        assert_eq!(name, format!("{}.{id}", instance.owner));
        let date = jiff::civil::DateTime::strptime("at(%Y-%m-%dT%H:%M:%S)", expression).unwrap();
        let stamp = jiff::tz::Offset::UTC.to_timestamp(date).unwrap();
        let at = Duration::from_secs(stamp.as_second().try_into().unwrap());
        assert!(at >= instance.hard_end && at < instance.hard_end + Duration::from_mins(1));
        assert!(at.as_secs().is_multiple_of(60));
        self.effects.schedule(
            now + COMMIT,
            &id,
            Action::Arm {
                schedule: name.into(),
                at,
            },
        );
    }

    fn launch(
        &mut self,
        aws: &Aws<'_>,
        input: &str,
        specifications: &str,
        token: &str,
        delay: &mut Duration,
    ) -> String {
        assert!(!input.contains("assets.invalid"));
        let boot = ec2_boot::start_in(input).unwrap();
        assert!(boot.pulls_by_unix_seconds <= boot.hard_end_unix_seconds);
        let specs: Vec<Resource> = serde_json::from_str(specifications).unwrap();
        let tags = specs
            .into_iter()
            .find_map(|resource| match resource {
                Resource::Instance { tags } => Some(tags),
                Resource::Volume => None,
            })
            .unwrap();
        let tag = |key| {
            tags.iter()
                .find(|tag| tag.key == key)
                .unwrap()
                .value
                .as_str()
        };
        let role = aws.check_boot(tag("pumpkin:role"), &boot, delay);
        let owner = tag("pumpkin:run");
        assert_eq!(token.len(), 64);
        assert!(
            self.instances
                .values()
                .all(|instance| instance.token != token)
        );
        if tag("pumpkin:role") == "final_judge" {
            assert!(
                self.instances
                    .iter()
                    .all(|(_, instance)| instance.owner != owner || instance.terminated()),
                "the judge started before work cleanup"
            );
            assert!(
                self.schedules
                    .values()
                    .all(|id| self.instances[id].owner != owner)
            );
        }
        let name = tag("Name")
            .strip_prefix(owner)
            .unwrap()
            .strip_prefix('.')
            .unwrap();
        let id = self.allocate(
            owner,
            name.to_owned().try_into().unwrap(),
            role.clone(),
            token,
            boot,
        );
        self.effects.schedule(
            aws.clock.now() + aws.case.visibility.commit(),
            &id,
            Action::Start,
        );
        if aws.inject(Fault::MalformedId) {
            "i-invalid".to_owned()
        } else {
            id
        }
    }

    fn mounts(
        assets: &BTreeMap<AssetDigest, Cached>,
        boot: &ec2_boot::Start,
        aws: &Aws<'_>,
    ) -> Result<Vec<containerd::BindMount>, String> {
        if aws.inject(Fault::Pull) {
            return Err("image pull failed".into());
        }
        ec2_boot::asset::mounts(&boot.role_image, &boot.assets, |image, digest| {
            let cached = &assets[&AssetDigest::from(digest.clone())];
            assert_eq!(reference(aws.region, &cached.image).as_str(), image);
            let mut payload = cached.payload.clone();
            if aws.inject(Fault::CorruptAsset) {
                *payload.last_mut().unwrap() ^= 1;
            }
            ec2_boot::asset::unpack(payload.as_slice(), digest, |path| {
                assert_eq!(path.as_str(), "weights");
                Ok(std::io::sink())
            })?;
            Ok(AbsolutePath::from_static("/opt/pumpkin/verified"))
        })
    }

    fn allocate(
        &mut self,
        owner: &str,
        name: Name,
        role: Name,
        token: &str,
        boot: ec2_boot::Start,
    ) -> String {
        // Another run can use the same launch name in this account.
        if self.instances.is_empty() {
            self.instances.insert(
                FOREIGN.into(),
                Instance {
                    owner: "other-run".into(),
                    guest: Guest::Running(Vec::new()),
                    hard_end: Duration::MAX,
                    console: None,
                    name: name.clone(),
                    role: role.clone(),
                    token: "f".repeat(64),
                    address: IpAddr::from([10, 1, 1, 2]),
                },
            );
        }
        let next = u32::try_from(self.instances.len()).unwrap();
        let id = format!("i-{next:08x}");
        let instance = Instance {
            hard_end: Duration::from_secs(boot.hard_end_unix_seconds),
            guest: Guest::Requested(Box::new(boot)),
            console: None,
            name,
            role,
            owner: owner.to_owned(),
            token: token.to_owned(),
            address: IpAddr::from((0x0a00_0000 + next).to_be_bytes()),
        };
        self.instances.insert(id.clone(), instance);
        id
    }

    fn describe(&mut self, aws: &Aws<'_>, now: Duration, args: &[&str]) -> Value {
        let mut owner = None;
        let mut ids = None;
        let mut token = None;
        for filter in args.iter().take_while(|arg| !arg.starts_with("--")) {
            let (field, values) = filter.split_once(",Values=").unwrap();
            match field {
                "Name=tag:pumpkin:run" => owner = Some(values),
                "Name=instance-id" => ids = Some(values),
                "Name=client-token" => token = Some(values),
                _ => unreachable!("unexpected EC2 filter {field}"),
            }
        }
        let visibility = aws.case.visibility;
        let hidden = match (owner, ids, token) {
            (Some(_), None, None) => self.lookup.hide_list(visibility),
            (Some(owner), None, Some(token)) => {
                if !self
                    .instances
                    .values()
                    .any(|i| i.token == token && i.owner == owner)
                {
                    assert_eq!(owner, "simulation");
                    self.unknown_tokens.insert(token.to_owned());
                }
                self.lookup.hide_name(visibility, now)
            }
            (Some("simulation"), Some(FIRST), None) if visibility == Visibility::DelayedLaunch => {
                assert!(
                    aws.case.fault != Fault::LostDelete || !aws.injected.get(),
                    "a cancelled launch retried admission"
                );
                self.delay.hide(now)
            }
            (None, Some(FIRST), None) if visibility == Visibility::DelayedDelete => {
                self.delay.hide(now)
            }
            (_, Some(_), None) => false,
            _ => unreachable!("unexpected EC2 ownership filters"),
        };
        // The stale exit arrives after agent-0 connects. Agent-1 is still starting.
        let stale = visibility == Visibility::SlowList && self.lookup.lists == 1 && ids.is_none();
        let mut found = Vec::new();
        for (id, instance) in &self.instances {
            if !instance.visible()
                || (stale && instance.name == Name::from_static("agent-1"))
                || (hidden && id == FIRST)
                || token.is_some_and(|token| token != instance.token)
                || owner.is_some_and(|run| run != instance.owner)
                || ids.is_some_and(|ids| !ids.split(',').any(|asked| asked == id))
            {
                continue;
            }
            if id == FIRST
                && owner.is_none()
                && ids.is_some()
                && visibility == Visibility::DelayedLaunch
            {
                self.delay.cleanup(instance, aws);
            }
            found.push(json!({
                "InstanceId": id,
                "ClientToken": instance.token,
                "State": {"Name": instance.status(stale)},
                "Tags": [{"Key": "pumpkin:run", "Value": instance.owner}]
            }));
        }
        if token.is_some() && found.is_empty() {
            self.lookup.missed += 1;
        }
        json!({"Reservations": [{"Instances": found}]})
    }
}

impl PrivatePeer for Aws<'_> {
    fn boot(&self, id: &SandboxId) -> Option<Duration> {
        let state = self.state.borrow();
        let instance = &state.instances[id.as_str()];
        if !matches!(instance.guest, Guest::Running(_)) {
            return None;
        }
        if self.case.visibility != Visibility::SlowList {
            return Some(Duration::ZERO);
        }
        let millis = if instance.role == Name::from_static("final_judge") {
            375
        } else if instance.name == Name::from_static("agent-0") {
            500
        } else {
            700
        };
        Some(Duration::from_millis(millis))
    }

    fn identity(&self, id: &SandboxId) -> Result<(Attestation, IpAddr), String> {
        let state = self.state.borrow();
        let instance = &state.instances[id.as_str()];
        assert!(!instance.terminated());
        assert!(state.schedules.values().any(|target| target == id.as_str()));
        let role = super::role(self.task.placed.workflow(), instance.role.as_str());
        let Guest::Running(mounts) = &instance.guest else {
            unreachable!("the guest must have mounted its assets before admission")
        };
        assert_eq!(mounts.len(), role.assets.len());
        for (mount, expected) in mounts.iter().zip(&role.assets) {
            assert!(mount.read_only);
            assert_eq!(mount.destination.as_str(), expected.path.as_str());
        }
        let wrong = id.as_str() == FIRST && self.inject(Fault::RejectIdentity);
        let document = json!({
            "accountId": ACCOUNT, "region": self.region, "privateIp": instance.address,
            "instanceId": if wrong { "i-ffffffff" } else { id.as_str() }
        })
        .to_string();
        let signature = STANDARD.encode(Sha256::digest(document.as_bytes()));
        let identity = ec2_boot::Identity {
            document,
            signature,
        };
        let attestation = Attestation::try_from(serde_json::to_vec(&identity).unwrap())?;
        Ok((attestation, instance.address))
    }
}
