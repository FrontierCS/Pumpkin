use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use ::modal::{Commands, Settings};
use provider::command::{Cause, Command, Failure};
use provider::simulation::{Backend, Peer, Reply, TunnelPeer};
use provider::{ImageRef, SandboxId, SandboxdRef, Simulated};
use schema::ir::{CompanionName, Image, Name, Runtime};
use schema::sandbox::{
    Endpoint, LISTEN_PORT, RegistrationGrant, SANDBOXD_GRANT, SANDBOXD_TLS_CERTIFICATE,
    SANDBOXD_TLS_KEY, TlsIdentity,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use stdx::time::Virtual;

use super::{
    Allocation, COMMIT, Change, Cloud, Effect, Effects, End, Fault, REPLY, Stats, Visibility,
};
use crate::task::Task;

pub(super) fn settings() -> Settings {
    serde_json::from_value(json!({
        "profile": "sim",
        "dials_from": "192.0.2.8",
        "images": {"registry": "sim", "repository": "pumpkin/roles"},
        "classes": {"container": {
            "cpu_millis": 8000, "memory_bytes": 32_u64 << 30, "startup_seconds": 10
        }}
    }))
    .unwrap()
}

pub(super) struct Modal<'w> {
    task: &'w Task,
    service: Commands,
    clock: Virtual,
    workspace: RefCell<Workspace>,
}

struct Workspace {
    case: Cloud,
    stats: Stats,
    live: BTreeMap<String, Tunnel>,
    finished: BTreeMap<String, String>,
    effects: Effects<Action>,
    setups: BTreeMap<String, Vec<Name>>,
    stalled: Option<Duration>,
}

enum Action {
    Start(Box<Tunnel>, Duration),
    End(End),
    Forget,
}

struct Tunnel {
    run: String,
    name: Name,
    grant: RegistrationGrant,
    first: bool,
    stage: Stage,
}

enum Stage {
    Allocated {
        role: Name,
        ports: Vec<u16>,
        args: Vec<String>,
        by: Duration,
    },
    Ready {
        endpoint: Endpoint,
        relay: Option<Relay>,
    },
}

struct Relay {
    endpoint: Endpoint,
    members: BTreeMap<CompanionName, (RegistrationGrant, TlsIdentity)>,
}

#[derive(Deserialize)]
struct Companion {
    image: String,
    name: CompanionName,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Relay {
    fn open(
        id: &str,
        ports: &[u16],
        args: &[String],
        companions: Vec<Companion>,
        main: &RegistrationGrant,
    ) -> Option<Self> {
        let address = args.windows(2).find(|pair| pair[0] == "--relay");
        let Some(address) = address else {
            assert!(companions.is_empty());
            assert_eq!(ports, [LISTEN_PORT]);
            return None;
        };
        let addr: std::net::SocketAddr = address[1].parse().unwrap();
        assert_eq!(ports, [LISTEN_PORT, addr.port()]);
        let names = args
            .windows(2)
            .filter(|pair| pair[0] == "--relayed")
            .map(|pair| pair[1].as_str());
        assert!(names.eq(companions.iter().map(|s| s.name.as_str())));
        let mut members = BTreeMap::new();
        for Companion {
            name,
            args,
            mut env,
            ..
        } in companions
        {
            assert!(args.iter().any(|arg| arg == "--tls"));
            let grant = RegistrationGrant::try_from(env.remove(SANDBOXD_GRANT).unwrap()).unwrap();
            assert_ne!(&grant, main);
            let identity =
                TlsIdentity::from_digits(&env[SANDBOXD_TLS_CERTIFICATE], &env[SANDBOXD_TLS_KEY])
                    .unwrap();
            assert_eq!(
                Sha256::digest(identity.key()).as_slice(),
                identity.certificate()
            );
            assert!(members.insert(name, (grant, identity)).is_none());
        }
        let endpoint = Endpoint::new(format!("relay-{id}.modal.test"), 443).unwrap();
        Some(Self { endpoint, members })
    }
}

#[derive(Deserialize)]
struct Request {
    run: String,
    #[serde(flatten)]
    call: Call,
}

#[derive(Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
enum Call {
    Create(Launch),
    Setup(Setup),
    List,
    Ended { ids: Vec<String> },
    Locate { name: Name },
    Delete { ids: Vec<String> },
    Console { id: String },
}

#[derive(Deserialize)]
struct Launch {
    image: String,
    name: Name,
    role: Name,
    ports: Vec<u16>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cpu_millis: u64,
    memory_mib: u64,
    gpu: Option<String>,
    source: String,
    hard_end_ns: u64,
}

impl Launch {
    fn check(&self, task: &Task) {
        let role = super::role(task.placed.workflow(), self.role.as_str());
        assert_eq!(self.image, format!("im-{}", role.image.hex()));
        assert_eq!(self.cpu_millis, role.needs.cpu_millis.get());
        assert_eq!(self.memory_mib << 20, role.needs.memory_bytes.get());
        assert_eq!(self.gpu.is_some(), role.needs.gpu.is_some());
        assert_eq!(self.source, "192.0.2.8/32");
        let user = format!("{}:{}", role.user.uid, role.user.gid);
        assert!(self.args.windows(2).any(|pair| pair == ["--user", &user]));
    }
}

#[derive(Deserialize)]
struct Setup {
    id: String,
    name: Name,
    ports: Vec<u16>,
    #[serde(rename = "sidecars")]
    companions: Vec<Companion>,
}

impl<'w> Modal<'w> {
    pub(super) fn new(case: Cloud, task: &'w Task, clock: Virtual) -> Self {
        let settings = settings();
        Self {
            task,
            service: settings.commands(
                Path::new("/tools/pumpkin-modal.py"),
                Path::new("/cache"),
                serde_json::from_value(json!({"name":"work","id":"en-work"})).unwrap(),
            ),
            clock,
            workspace: RefCell::new(Workspace {
                case,
                stats: Stats::default(),
                live: BTreeMap::new(),
                finished: BTreeMap::new(),
                effects: Effects::default(),
                setups: BTreeMap::new(),
                stalled: None,
            }),
        }
    }

    pub(super) fn running(&self, run: &str) -> usize {
        self.workspace
            .borrow()
            .live
            .values()
            .filter(|t| t.run == run)
            .count()
    }

    fn setup(&self, workspace: &mut Workspace, setup: Setup, by: Duration) -> Value {
        let tunnel = workspace.live.get_mut(&setup.id).unwrap();
        assert_eq!(tunnel.name, setup.name);
        workspace
            .setups
            .entry(tunnel.run.clone())
            .or_default()
            .push(setup.name);
        let Stage::Allocated {
            role,
            ports,
            args,
            by: deadline,
        } = &tunnel.stage
        else {
            unreachable!("the provider must issue setup only once")
        };
        assert_eq!(by, *deadline);
        assert_eq!(setup.ports, *ports);
        let role = super::role(self.task.placed.workflow(), role.as_str());
        let companions = match &role.runtime {
            Runtime::Runner(runner) => runner.companions.as_slice(),
            _ => &[],
        };
        assert_eq!(setup.companions.len(), companions.len());
        for (request, built) in setup.companions.iter().zip(companions) {
            assert_eq!(request.name, built.name);
            assert_eq!(request.image, format!("im-{}", built.image.hex()));
        }
        let endpoint = Endpoint::new(format!("{}.modal.test", setup.id), 443).unwrap();
        let relay = Relay::open(&setup.id, ports, args, setup.companions, &tunnel.grant);
        let mut tunnels: Vec<_> = std::iter::once(&endpoint)
            .chain(relay.as_ref().map(|r| &r.endpoint))
            .map(|ep| json!({"host": ep.host(), "port": ep.port()}))
            .collect();
        tunnel.stage = Stage::Ready { endpoint, relay };
        if workspace.inject(Fault::MissingTunnel) {
            tunnels.clear();
        }
        json!({"ok": {"tunnels": tunnels, "phases": []}})
    }

    pub(super) fn check(
        self,
        fault: Option<runtime::SimulationFault>,
        report: &runtime::Simulation,
    ) -> Stats {
        use runtime::SimulationFault;

        let workspace = self.workspace.into_inner();
        let setups = workspace
            .setups
            .get("simulation")
            .map_or(&[][..], Vec::as_slice);
        match fault {
            Some(
                SimulationFault::InterruptAfter(_)
                | SimulationFault::CrashAfterTornAllocation
                | SimulationFault::CrashAfterFailedRepair
                | SimulationFault::CrashAfterDispatch(_),
            ) => {
                assert_eq!(setups, []);
            }
            Some(SimulationFault::FailAllocationWrite) => {
                assert!(!setups.contains(&workspace.stats.launches[0].name));
            }
            _ => {}
        }
        if workspace.case.visibility == Visibility::DelayedLaunch {
            assert_eq!(setups.len(), 2);
            super::cancelled_setup(
                report,
                &Name::from_static("agent-0"),
                workspace.stalled.unwrap(),
            );
        }
        let live = workspace.live.len() as u64;
        assert_eq!(
            workspace.stats.launches.len() as u64,
            workspace.stats.deleted + live
        );
        Stats {
            live,
            ..workspace.stats
        }
    }
}

impl Simulated for Modal<'_> {
    fn backend(&self) -> Backend<'_> {
        Backend::Tunnel {
            service: &self.service,
            peer: self,
        }
    }

    fn clock(&self) -> Virtual {
        self.clock.clone()
    }

    fn advance(&self, now: Duration) -> Option<Duration> {
        self.workspace.borrow_mut().advance(now)
    }
}

impl Workspace {
    fn advance(&mut self, now: Duration) -> Option<Duration> {
        while let Some(Effect { at, id, change }) = self.effects.due(now) {
            let change = match change {
                Action::Start(tunnel, timeout) => {
                    assert!(self.live.insert(id.clone(), *tunnel).is_none());
                    self.effects
                        .schedule(at + timeout, &id, Action::End(End::Timeout));
                    Change::Created
                }
                Action::End(cause) => {
                    let Some(tunnel) = self.live.remove(&id) else {
                        continue;
                    };
                    if let Stage::Ready {
                        relay: Some(relay), ..
                    } = tunnel.stage
                    {
                        assert!(relay.members.is_empty(), "a companion was never admitted");
                    }
                    self.finished.insert(id.clone(), tunnel.run);
                    self.stats.deleted += 1;
                    if self.case.visibility == Visibility::Forgotten {
                        self.effects
                            .schedule(at + Duration::from_hours(1), &id, Action::Forget);
                    }
                    Change::Ended(cause)
                }
                Action::Forget => {
                    assert!(self.finished.remove(&id).is_some());
                    Change::Forgotten
                }
            };
            self.stats.effects.push(Effect { at, id, change });
        }
        self.effects.wake()
    }

    fn delay(&mut self, call: &Call, now: Duration, by: Duration) -> Duration {
        let visibility = self.case.visibility;
        let late = matches!(call, Call::Create(_)) && self.inject(Fault::LateLaunch);
        let stalled = visibility == Visibility::DelayedLaunch
            && matches!(call, Call::Setup(setup) if setup.name == Name::from_static("agent-0"));
        if stalled {
            assert!(self.stalled.replace(by).is_none());
        }
        if late || stalled {
            by.saturating_sub(now)
        } else if matches!(
            visibility,
            Visibility::DelayedDelete | Visibility::SlowReply
        ) && matches!(call, Call::Delete { .. })
        {
            Duration::from_secs(1)
        } else if matches!(call, Call::Create(_)) {
            visibility.commit().max(REPLY)
        } else {
            REPLY
        }
    }

    fn inject(&mut self, fault: Fault) -> bool {
        let hit = self.case.fault == fault && !self.stats.injected;
        self.stats.injected |= hit;
        hit
    }

    fn launch(
        &mut self,
        run: String,
        launch: Launch,
        now: Duration,
        delay: Duration,
        by: Duration,
    ) -> Option<Value> {
        if self.inject(Fault::Unsent) {
            return Some(json!({"unsent": "the sandboxd file has changed"}));
        }
        let seconds = Duration::from_nanos(launch.hard_end_ns)
            .saturating_sub(now)
            .as_secs();
        if !(1..=86_400).contains(&seconds) {
            return Some(json!({"unsent": "outside Modal's timeout range"}));
        }
        let Launch {
            name,
            role,
            ports,
            mut env,
            args,
            ..
        } = launch;
        if role == Name::from_static("final_judge") {
            assert!(
                self.live.values().all(|tunnel| tunnel.run != run),
                "the judge started before work cleanup"
            );
        }
        let grant = RegistrationGrant::try_from(env.remove(SANDBOXD_GRANT).unwrap()).unwrap();
        let id = format!("sb-{}", self.stats.launches.len() + 1);
        self.stats.launches.push(Allocation {
            run: run.clone(),
            name: name.clone(),
            role: role.clone(),
            id: id.clone(),
        });
        let first = self.stats.launches.len() == 1;
        self.effects.schedule(
            now + self.case.visibility.commit(),
            &id,
            Action::Start(
                Box::new(Tunnel {
                    run,
                    name,
                    grant,
                    first,
                    stage: Stage::Allocated {
                        role,
                        ports,
                        args,
                        by,
                    },
                }),
                Duration::from_secs(seconds),
            ),
        );
        (!self.inject(Fault::LostLaunch)).then(|| json!({"ok": {
                    "id": id,
                    "phases": [{"name": "create", "began_ns": now.as_nanos(), "took_ns": delay.as_nanos()}]
                }}))
    }

    fn delete(&mut self, run: &str, ids: Vec<String>, now: Duration) -> Value {
        self.stats.lookup.check(self.case);
        let after = if self.case.visibility == Visibility::DelayedDelete {
            Duration::from_millis(500)
        } else {
            COMMIT
        };
        let mut failed = BTreeMap::new();
        for id in ids {
            assert!(self.stats.launches.iter().any(|launch| launch.id == id));
            if let Some(tunnel) = self.live.get(&id) {
                assert_eq!(tunnel.run, run);
                self.effects
                    .schedule(now + after, &id, Action::End(End::Deleted));
            } else if let Some(owner) = self.finished.get(&id) {
                assert_eq!(owner, run);
            } else {
                failed.insert(id, "NotFoundError");
            }
        }
        json!({"ok": {"failed": failed}})
    }
}

impl Peer for Modal<'_> {
    fn publish_image(&self, image: &Image) -> Result<ImageRef, String> {
        let mut workspace = self.workspace.borrow_mut();
        let cause = workspace.case.fault;
        let fault = match cause {
            Fault::Registry(fault) if workspace.inject(cause) => Some(fault),
            _ => None,
        };
        self.task.store.verify(image, fault)?;
        Ok(format!("im-{}@{image}", image.hex()).into())
    }

    fn sandboxd(&self) -> SandboxdRef {
        format!("/bin/sandboxd@sha256:{}", "2".repeat(64)).into()
    }

    fn execute(&self, now: Duration, command: &Command) -> Reply {
        assert_eq!(command.program, "uv");
        let request: Request = serde_json::from_slice(command.input.as_deref().unwrap()).unwrap();
        let mut workspace = self.workspace.borrow_mut();
        let at = self.clock.now();
        workspace.stats.commands += 1;
        let visibility = workspace.case.visibility;
        let delay = workspace.delay(&request.call, now, command.by);
        let answer = match request.call {
            Call::Create(launch) => {
                launch.check(self.task);
                workspace.launch(request.run, launch, at, delay, command.by)
            }
            Call::Setup(setup) => {
                assert_eq!(workspace.live[&setup.id].run, request.run);
                Some(self.setup(&mut workspace, setup, command.by))
            }
            Call::Locate { name } => {
                let hidden = workspace.stats.lookup.hide_name(visibility, now);
                let ids = workspace
                    .live
                    .iter()
                    .filter(|(_, tunnel)| {
                        tunnel.run == request.run && tunnel.name == name && !hidden
                    })
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>();
                let missing = ids.is_empty();
                let answer = json!({"ok": ids});
                workspace.stats.first_lookup.entry(name).or_insert(at);
                workspace.stats.lookup.missed += u64::from(missing);
                Some(answer)
            }
            Call::List => {
                let hidden = workspace.stats.lookup.hide_list(visibility);
                let listed: Vec<_> = workspace
                    .live
                    .iter()
                    .filter(|(_, tunnel)| tunnel.run == request.run && !hidden)
                    .map(|(id, _)| id)
                    .collect();
                Some(json!({"ok": listed}))
            }
            Call::Ended { ids } => {
                let ended: Vec<_> = ids
                    .iter()
                    .filter(|id| workspace.finished.get(*id) == Some(&request.run))
                    .collect();
                Some(json!({"ok": ended}))
            }
            Call::Delete { ids } => {
                let answer = workspace.delete(&request.run, ids, at);
                (!workspace.inject(Fault::LostDelete)).then_some(answer)
            }
            Call::Console { id } => Some(if workspace.live.contains_key(&id) {
                json!({"ok": ""})
            } else {
                json!({"error": format!("Modal holds no sandbox {id}")})
            }),
        };
        let output = answer
            .map(|reply| serde_json::to_vec(&reply).unwrap())
            .ok_or_else(|| Failure {
                cause: Cause::Unwatched,
                message: "lost the Modal helper's reply".into(),
            });
        Reply { delay, output }
    }
}

impl TunnelPeer for Modal<'_> {
    fn relay(
        &self,
        id: &SandboxId,
        endpoint: &Endpoint,
        name: &CompanionName,
        grant: &RegistrationGrant,
        certificate: &[u8],
    ) -> Result<(), String> {
        let mut workspace = self.workspace.borrow_mut();
        let tunnel = workspace
            .live
            .get_mut(id.as_str())
            .ok_or("unknown sandbox")?;
        let Stage::Ready {
            relay: Some(relay), ..
        } = &mut tunnel.stage
        else {
            return Err("missing relay".into());
        };
        let (issued, identity) = relay
            .members
            .remove(name)
            .ok_or("missing relayed companion")?;
        assert_eq!(endpoint, &relay.endpoint);
        assert_eq!(grant, &issued);
        assert_eq!(certificate, identity.certificate());
        if relay.members.is_empty() && workspace.inject(Fault::RejectCompanion) {
            return Err("the last companion rejected admission".into());
        }
        Ok(())
    }

    fn admit(
        &self,
        id: &SandboxId,
        endpoint: &Endpoint,
        grant: &RegistrationGrant,
    ) -> Result<(), String> {
        let mut workspace = self.workspace.borrow_mut();
        let tunnel = workspace.live.get(id.as_str()).ok_or("unknown sandbox")?;
        let Stage::Ready {
            endpoint: expected, ..
        } = &tunnel.stage
        else {
            unreachable!("the provider cannot return an endpoint before setup")
        };
        assert_eq!(endpoint, expected);
        assert_eq!(grant, &tunnel.grant);
        if tunnel.first && workspace.inject(Fault::RejectIdentity) {
            return Err("the sandbox rejected the registration grant".into());
        }
        Ok(())
    }
}
