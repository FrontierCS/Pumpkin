//! Containerd's placement policy, role preparation and sandbox lifecycle.
//! The simulator runs the same operation plan against an in-memory daemon.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use containerd::simulation::Daemon;
use containerd::{
    BindMount, Confinement, ContainerSpec, ContainerSummary, Creation, DEFAULT_PIDS_LIMIT,
    NetworkMode, RunConfig,
};
use provider::{
    Create, Created, HeldAsset, ImageRef, Reservation, Role, RunTag, SandboxId, Sweep, Undeleted,
};
use schema::ir::{AbsolutePath, Argv, Name};
use schema::sandbox::{
    RelativePath, SANDBOXCTL_PATH, SANDBOXD_PATH, SOCKET_NAME, SocketDial, secret_path,
};
use schema::workflow::Class;
use serde::Deserialize as _;
use serde_json::{Value, json};
use stdx::Context as _;

mod allocation;
#[cfg(all(target_os = "linux", feature = "live"))]
mod assets;
#[cfg(all(target_os = "linux", feature = "live"))]
mod cpus;
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
mod plan;

#[cfg(all(target_os = "linux", feature = "live"))]
pub use assets::AssetCache;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use linux::{Containerd, Reached};

pub const HOST: placement::Host = placement::Host {
    class: Name::from_static("container"),
    policy: placement::Policy {
        classes: placement::Classes::Fixed(
            "run on a containerd host with enough CPU and memory for this role",
        ),
        resources: None,
        companions: None,
        asset_path: Some(containerd::asset_path),
    },
    companions: false,
    assets: true,
    trusted: false,
};

/// [`HOST`], holding trusted roles if the configuration gives them secrets.
pub fn host(trusted: bool) -> placement::Host {
    placement::Host { trusted, ..HOST }
}

const GATEWAY_DIR: &str = "/.pumpkin/gateway";

const RUN_LABEL: &str = "pumpkin.run";
const ROLE_LABEL: &str = "pumpkin.role";
const LOG_LABEL: &str = "pumpkin.log";

/// The secret files of the machine's configuration that a trusted role may name, by name. A
/// provider without them gives no role a trusted role's access.
pub type Secrets = BTreeMap<Name, AbsolutePath>;

// What a sandbox on the host's network reads to resolve names, as Docker's host network mode
// gives it.
const HOST_NETWORK_FILES: [&str; 2] = ["/etc/resolv.conf", "/etc/hosts"];

const DEFAULT_PATH_ENV: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub struct Simulated {
    pub daemon: Daemon,
    reserved: RefCell<BTreeMap<String, Weak<allocation::Shares>>>,
}

const CORES: u32 = 24;

fn virtual_cores() -> Vec<Vec<u32>> {
    (0..CORES).map(|cpu| vec![cpu]).collect()
}

impl Simulated {
    pub fn new(daemon: Daemon) -> Self {
        Self {
            daemon,
            reserved: RefCell::default(),
        }
    }

    pub fn class() -> Class {
        const CPU: NonZeroU64 = NonZeroU64::new(CORES as u64 * schema::ir::MILLIS_PER_CPU).unwrap();
        const MEMORY: NonZeroU64 = NonZeroU64::new(96 << 30).unwrap();
        const STARTUP: NonZeroU64 = NonZeroU64::new(10).unwrap();
        Class {
            offers: HOST.offers(CPU, MEMORY, BTreeSet::new()),
            startup_seconds: STARTUP,
            usd_per_hour: None,
        }
    }

    pub fn fits(phases: &[Vec<Role>]) -> Result<(), String> {
        allocation::capacity(&virtual_cores(), phases).map(|_| ())
    }
}

impl provider::simulation::LocalPeer for Simulated {
    fn running(&self, id: &SandboxId) -> bool {
        self.daemon.running(id.as_str())
    }
}

impl provider::Simulated for Simulated {
    fn backend(&self) -> provider::simulation::Backend<'_> {
        provider::simulation::Backend::Local(self)
    }

    fn clock(&self) -> stdx::time::Virtual {
        self.daemon.clock.clone()
    }

    fn reserve(&self, run: &RunTag, phases: &[Vec<Role>]) -> Result<Reservation, String> {
        let cores = virtual_cores();
        let layout = allocation::capacity(&cores, phases)?;
        let mut reserved = self.reserved.borrow_mut();
        let mut held = allocation::Held::default();
        // The reservation owns the shares. Like unlocked ledger entries, expired
        // reservations are discarded on the next allocation.
        reserved.retain(|tag, entry| {
            let Some(shares) = entry.upgrade() else {
                return false;
            };
            held.add(tag, &shares);
            true
        });
        let shares = Rc::new(layout.beside(run, held)?);
        reserved.insert(run.as_str().to_owned(), Rc::downgrade(&shares));
        Ok(Reservation::new(shares))
    }
}

impl Sweep for Simulated {
    fn confirm(&self, run: &RunTag, id: &SandboxId, operation: &Value) -> Result<(), String> {
        self.daemon
            .confirm(id.as_str(), creation(operation)?, RUN_LABEL, run.as_str())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        delete(ids, |id| {
            self.daemon.remove(id, |labels| owned_log(run, id, labels))
        })
    }

    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        self.daemon.list(&run_filter(run)).map(ids)
    }
}

struct Prepared<'p> {
    service: plan::Service<'p>,
    cpus: Vec<String>,
    run: RunTag,
    role: Name,
    reference: ImageRef,
    image: String,
    parent: String,
    env: Vec<String>,
    cwd: AbsolutePath,
    logs: AbsolutePath,
    secrets: Option<&'p Secrets>,
}

impl<'p> Prepared<'p> {
    fn simulated(
        provider: &'p Simulated,
        run: &RunTag,
        role: &Role,
        reference: &ImageRef,
    ) -> Result<Self, String> {
        // Recovery can open a plan after the run has released its cores.
        // Only a live assignment can supply the CPU set required by create.
        let cpus = match provider
            .reserved
            .borrow()
            .get(run.as_str())
            .and_then(Weak::upgrade)
        {
            Some(shares) => allocation::for_role(&shares, run, role)?,
            None => Vec::new(),
        };
        Ok(Self {
            service: plan::Service::Simulated(provider),
            cpus,
            run: run.clone(),
            role: role.name.clone(),
            reference: reference.clone(),
            image: reference.as_str().to_owned(),
            parent: reference.as_str().to_owned(),
            env: Vec::new(),
            cwd: AbsolutePath::root(),
            logs: AbsolutePath::from_static("/logs"),
            secrets: None,
        })
    }

    fn config(
        &self,
        create: &Create,
        dial: &SocketDial,
        timeout: Duration,
    ) -> Result<RunConfig, String> {
        if create.run.as_str() != self.run.as_str()
            || create.role.name != self.role
            || create.image.as_str() != self.reference.as_str()
        {
            return Err("the sandbox does not match its prepared run, role and image".into());
        }
        let cpuset = self
            .cpus
            .get(create.instance as usize)
            .ok_or("the sandbox instance has no reserved CPUs")?
            .clone();
        let id = format!("{}.{}", create.run.as_str(), create.name);
        let log_path = self
            .logs
            .join(&RelativePath::try_from(format!("{id}.log"))?);
        let mounts = build_mounts(create, &dial.dir, self.secrets)?;
        let spec = build_spec(
            &id,
            create,
            cpuset,
            self.cwd.clone(),
            self.env.clone(),
            mounts,
        )?;
        let labels = BTreeMap::from([
            (RUN_LABEL.to_owned(), create.run.as_str().to_owned()),
            (ROLE_LABEL.to_owned(), create.role.name.to_string()),
            (LOG_LABEL.to_owned(), log_path.as_str().to_owned()),
        ]);
        Ok(RunConfig {
            id,
            image: self.image.clone(),
            parent_chain_id: self.parent.clone(),
            labels,
            spec,
            log_path,
            timeout,
        })
    }
}

fn checkpoint(id: &SandboxId, at: Creation) -> provider::Checkpoint<'_> {
    match at {
        Creation::NotStarted => provider::Checkpoint::Withdrawn,
        _ => provider::Checkpoint::Pending(id, json!(at)),
    }
}

fn created(id: &SandboxId, result: Result<(), String>) -> Result<Created, String> {
    result.map_err(|why| {
        format!(
            "{why}; check container {} and its lease and snapshot on cleanup",
            id.as_str()
        )
    })?;
    Ok(Created {
        id: id.clone(),
        phases: Vec::new(),
    })
}

fn build_mounts(
    create: &Create,
    gateway_dir: &Path,
    secrets: Option<&Secrets>,
) -> Result<Vec<BindMount>, String> {
    let sandboxd_path = AbsolutePath::try_from(create.sandboxd.as_str().to_owned())?;
    let gateway = gateway_dir.to_str().ok_or_else(|| {
        format!(
            "the gateway directory {} must be UTF-8",
            gateway_dir.display()
        )
    })?;
    let gateway_path = AbsolutePath::try_from(gateway.replace(std::path::MAIN_SEPARATOR, "/"))?;
    let mut mounts = vec![
        BindMount {
            source: sandboxd_path.clone(),
            destination: AbsolutePath::from_static(SANDBOXD_PATH),
            read_only: true,
        },
        BindMount {
            source: gateway_path,
            destination: AbsolutePath::from_static(GATEWAY_DIR),
            read_only: true,
        },
    ];
    if create.ops {
        mounts.push(BindMount {
            source: sandboxd_path,
            destination: AbsolutePath::from_static(SANDBOXCTL_PATH),
            read_only: true,
        });
    }
    for HeldAsset { path, reference } in &create.assets {
        let source = AbsolutePath::try_from(reference.as_str().to_owned())?;
        mounts.push(BindMount {
            source,
            destination: AbsolutePath::from(path),
            read_only: true,
        });
    }
    if let Some(trusted) = &create.role.trusted {
        let Some(secrets) = secrets else {
            return Err(format!(
                "role `{}` is trusted, and the configuration trusts no role: add \
                 `[containerd.trusted]`, or remove the role's `trusted`",
                create.role.name
            ));
        };
        for file in HOST_NETWORK_FILES {
            let path = AbsolutePath::try_from(file.to_owned())?;
            mounts.push(BindMount {
                source: path.clone(),
                destination: path,
                read_only: true,
            });
        }
        for name in &trusted.secrets {
            let source = secrets.get(name).ok_or_else(|| {
                format!(
                    "role `{}` needs secret `{name}`, which `[containerd.trusted.secrets]` \
                     doesn't name: add its file there",
                    create.role.name
                )
            })?;
            mounts.push(BindMount {
                source: source.clone(),
                destination: secret_path(name),
                read_only: true,
            });
        }
    }
    Ok(mounts)
}

fn build_spec(
    id: &str,
    create: &Create,
    cpuset: String,
    cwd: AbsolutePath,
    mut env: Vec<String>,
    mounts: Vec<BindMount>,
) -> Result<ContainerSpec, String> {
    let role = &create.role;
    if !env.iter().any(|entry| entry.starts_with("PATH=")) {
        env.push(DEFAULT_PATH_ENV.to_owned());
    }

    let mut command = vec![
        SANDBOXD_PATH.to_owned(),
        format!("{GATEWAY_DIR}/{SOCKET_NAME}"),
        // The containerd seccomp profile excludes io_uring.
        "--epoll".to_owned(),
    ];
    if create.ops {
        command.push("--ops".to_owned());
    }
    if create.model {
        command.push("--model".to_owned());
    }
    let argv = Argv::try_from(command)?;

    Ok(ContainerSpec {
        confinement: Confinement {
            uid: role.user.uid,
            gid: role.user.gid,
            cpu_millis: role.resources.cpu_millis,
            cpuset: Some(cpuset),
            memory_bytes: role.resources.memory_bytes.into(),
            pids_limit: DEFAULT_PIDS_LIMIT,
            network: if role.trusted.is_some() {
                NetworkMode::Host
            } else {
                NetworkMode::None
            },
        },
        argv,
        cwd,
        env,
        mounts,
        cgroups_path: None,
        hostname: Some(id.to_owned()),
    })
}

fn run_filter(run: &RunTag) -> String {
    format!("labels.\"{RUN_LABEL}\"=={}", run.as_str())
}

fn creation(token: &Value) -> Result<Creation, String> {
    Creation::deserialize(token).context("reading the pending containerd operation")
}

fn ids(listed: Vec<String>) -> Vec<SandboxId> {
    listed.into_iter().map(SandboxId::from).collect()
}

fn owned_log(
    run: &RunTag,
    id: &str,
    labels: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, String> {
    if labels.get(RUN_LABEL).map(String::as_str) != Some(run.as_str()) {
        return Err(format!(
            "container {id} is another run's sandbox, not run {}'s, so it was left: name \
             only the run's own, which its list finds",
            run.as_str()
        ));
    }
    Ok(labels.get(LOG_LABEL).map(PathBuf::from))
}

fn deleted(id: &str, result: Result<(), String>) -> Result<(), String> {
    result.context(format_args!("cannot confirm removal of container `{id}`"))
}

fn delete(ids: &[SandboxId], remove: impl Fn(&str) -> Result<(), String>) -> Result<(), Undeleted> {
    let failures = ids.iter().filter_map(|sandbox| {
        let id = sandbox.as_str();
        deleted(id, remove(id))
            .err()
            .map(|why| (sandbox.clone(), why))
    });
    Undeleted::of(failures.collect())
}

fn console_log(
    run: &RunTag,
    id: &SandboxId,
    containers: &[ContainerSummary],
    logs: &AbsolutePath,
) -> Result<PathBuf, String> {
    let Some(found) = containers.iter().find(|c| c.id == id.as_str()) else {
        return Err(format!(
            "container {} is no sandbox of run {}: name one that the run's list finds",
            id.as_str(),
            run.as_str()
        ));
    };
    let log = owned_log(run, id.as_str(), &found.labels)?;
    Ok(log.unwrap_or_else(|| Path::new(logs.as_str()).join(format!("{}.log", id.as_str()))))
}
