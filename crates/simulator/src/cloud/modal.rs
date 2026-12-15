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

use super::{Allocation, Cloud, Fault, Stats};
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
}

struct Tunnel {
    name: Name,
    endpoint: Endpoint,
    grant: RegistrationGrant,
    relay: Option<Relay>,
    first: bool,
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
    #[serde(rename = "sidecars")]
    companions: Vec<Companion>,
    env: BTreeMap<String, String>,
}

impl<'w> Modal<'w> {
    pub(super) fn new(case: Cloud, task: &'w Task) -> Self {
        let settings = settings();
        Self {
            task,
            service: settings.commands(Path::new("/tools/pumpkin-modal.py"), Path::new("/cache")),
            clock: Virtual::default(),
            workspace: RefCell::new(Workspace {
                case,
                stats: Stats::default(),
                live: BTreeMap::new(),
            }),
        }
    }

    fn check_images(&self, launch: &Launch) {
        let role = super::role(self.task.placed.workflow(), launch.role.as_str());
        assert_eq!(launch.image, format!("im-{}", role.image.hex()));
        let companions = match &role.runtime {
            Runtime::Runner(runner) => runner.companions.as_slice(),
            _ => &[],
        };
        assert_eq!(launch.companions.len(), companions.len());
        for (request, built) in launch.companions.iter().zip(companions) {
            assert_eq!(request.name, built.name);
            assert_eq!(request.image, format!("im-{}", built.image.hex()));
        }
    }

    pub(super) fn check(self) -> Stats {
        let workspace = self.workspace.into_inner();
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
}

impl Workspace {
    fn inject(&mut self, fault: Fault) -> bool {
        let hit = self.case.fault == fault && !self.stats.injected;
        self.stats.injected |= hit;
        hit
    }

    fn launch(&mut self, launch: Launch, now: Duration, delay: Duration) -> Option<Value> {
        let Launch {
            name,
            role,
            ports,
            mut env,
            args,
            companions,
            ..
        } = launch;
        if role == Name::from_static("final_judge") {
            assert!(
                self.live.is_empty(),
                "the judge started before work cleanup"
            );
        }
        let grant = RegistrationGrant::try_from(env.remove(SANDBOXD_GRANT).unwrap()).unwrap();
        let id = format!("sb-{}", self.stats.launches.len() + 1);
        self.stats.launches.push(Allocation {
            name: name.clone(),
            role,
            id: id.clone(),
        });
        let endpoint = Endpoint::new(format!("{id}.modal.test"), 443).unwrap();
        let relay = Relay::open(&id, &ports, &args, companions, &grant);
        let mut tunnels: Vec<_> = std::iter::once(&endpoint)
            .chain(relay.as_ref().map(|r| &r.endpoint))
            .map(|ep| json!({"host": ep.host(), "port": ep.port()}))
            .collect();
        let first = self.stats.launches.len() == 1;
        self.live.insert(
            id.clone(),
            Tunnel {
                name,
                endpoint,
                grant,
                relay,
                first,
            },
        );
        if self.inject(Fault::MissingTunnel) {
            tunnels.clear();
        }
        (!self.inject(Fault::LostLaunch)).then(|| json!({"ok": {
                    "id": id, "tunnels": tunnels,
                    "phases": [{"name": "create", "began_ns": now.as_nanos(), "took_ns": delay.as_nanos()}]
                }}))
    }

    fn delete(&mut self, ids: Vec<String>) {
        self.stats.lookup.check(self.case);
        for id in ids {
            assert!(self.stats.launches.iter().any(|launch| launch.id == id));
            if let Some(tunnel) = self.live.remove(&id) {
                if let Some(relay) = tunnel.relay {
                    assert!(relay.members.is_empty(), "a companion was never admitted");
                }
                self.stats.deleted += 1;
            }
        }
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
        assert_eq!(request.run, "simulation");
        let mut workspace = self.workspace.borrow_mut();
        workspace.stats.commands += 1;
        let visibility = workspace.case.visibility;
        let late = matches!(request.call, Call::Create(_)) && workspace.inject(Fault::LateLaunch);
        let delay = if late {
            command.by.saturating_sub(now)
        } else {
            Duration::from_millis(1)
        };
        let answer = match request.call {
            Call::Create(launch) => {
                self.check_images(&launch);
                workspace.launch(launch, now, delay)
            }
            Call::Locate { name } => {
                let hidden = workspace.stats.lookup.hide_name(visibility, now);
                let ids = workspace
                    .live
                    .iter()
                    .filter(|(_, tunnel)| tunnel.name == name && !hidden)
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>();
                Some(json!({"ok": ids}))
            }
            Call::List => {
                let hidden = workspace.stats.lookup.hide_list(visibility);
                let listed: Vec<_> = workspace.live.keys().filter(|_| !hidden).collect();
                Some(json!({"ok": listed}))
            }
            Call::Ended { ids } => {
                assert!(ids.iter().all(|id| workspace.live.contains_key(id)));
                Some(json!({"ok": []}))
            }
            Call::Delete { ids } => {
                workspace.delete(ids);
                (!workspace.inject(Fault::LostDelete)).then(|| json!({"ok": {"failed": {}}}))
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
        let relay = workspace
            .live
            .get_mut(id.as_str())
            .and_then(|tunnel| tunnel.relay.as_mut())
            .ok_or("missing relay")?;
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
        assert_eq!(endpoint, &tunnel.endpoint);
        assert_eq!(grant, &tunnel.grant);
        if tunnel.first && workspace.inject(Fault::RejectIdentity) {
            return Err("the sandbox rejected the registration grant".into());
        }
        Ok(())
    }
}
