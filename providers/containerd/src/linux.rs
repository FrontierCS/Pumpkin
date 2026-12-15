use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::num::NonZeroU64;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use containerd::{Client, ImageInfo, Platform, Version, check_cgroup_v2, check_seccomp};
use provider::operation::{Plan, Prepare, Source};
use provider::{
    Assets, ImageRef, Meeting, Provider, PublishError, Ready, Reservation, Role, RunTag, SandboxId,
    SandboxdRef, Sweep, Undeleted,
};
use schema::ir::{AbsolutePath, Image};
use schema::sandbox::SANDBOXD_PATH;
use schema::workflow::{Class, Offers};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use stdx::Context as _;

use super::cpus::Cpus;
use super::plan::{Connection, Service};
use super::{
    AssetCache, HOST, Prepared, RUN_LABEL, cpus, creation, delete, ids, owned_log, run_filter,
};

const STARTUP_SECONDS: NonZeroU64 = NonZeroU64::MIN.saturating_add(539);

const CONSOLE_TAIL_LINES: usize = 20;
const CONSOLE_READ_CAP: u64 = 64 << 10;

/// Local sandbox provider backed by a `containerd` daemon over its Unix socket.
#[derive(Debug)]
pub struct Containerd {
    reached: Reached,
    ready: Ready,
    cpus: Cpus,
    assets: AssetCache,
    logs_dir: PathBuf,
}

impl Containerd {
    /// Checks cgroup v2 (`cpuset` included), seccomp, and host resources, then returns a provider.
    pub fn connect(client: Client, assets: AssetCache, logs_dir: PathBuf) -> Result<Self, String> {
        check_cgroup_v2(true)?;
        check_seccomp()?;
        let version = client.version();
        let memory_bytes = host_memory_bytes()?;
        let id = ledger_id(client.socket(), client.namespace());
        let cpus = Cpus::of_machine(&id)?;
        let offers = HOST.offers(cpus.cpu_millis(), memory_bytes, cpus::flags()?);
        let ready = ready(client.socket(), client.namespace(), version, offers);
        Ok(Self {
            reached: Reached { client },
            ready,
            cpus,
            assets,
            logs_dir,
        })
    }

    /// Connects to containerd solely to sweep a run's containers, skipping host confinement checks.
    pub fn reach(socket: &Path, namespace: &str) -> Result<Reached, String> {
        let client = Client::connect(socket, namespace)?;
        Ok(Reached { client })
    }
}

/// Containerd handle reached solely to list and delete a run's containers ([`Containerd::reach`]).
#[derive(Debug)]
pub struct Reached {
    client: Client,
}

impl Sweep for Reached {
    fn confirm(&self, run: &RunTag, id: &SandboxId, operation: &Value) -> Result<(), String> {
        self.client
            .confirm(id.as_str(), creation(operation)?, RUN_LABEL, run.as_str())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        delete(ids, |id| {
            self.client
                .remove_checked(id, |labels| owned_log(run, id, labels))
        })
    }

    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        self.client.list_owned(&run_filter(run)).map(ids)
    }
}

impl Sweep for Containerd {
    fn confirm(&self, run: &RunTag, id: &SandboxId, operation: &Value) -> Result<(), String> {
        self.reached.confirm(run, id, operation)
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        self.reached.delete(run, ids)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        self.reached.list(run)
    }
}

impl Provider for Containerd {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, run: &RunTag, phases: &[Vec<Role>]) -> Result<Reservation, String> {
        cpus::reserve(&self.cpus, run, phases)
    }

    fn fits(&self, phases: &[Vec<Role>]) -> Result<(), String> {
        super::allocation::capacity(&self.cpus.cores, phases).map(|_| ())
    }

    fn publish_image(
        &self,
        image: &Image,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        let info = self
            .reached
            .client
            .find_image_by_digest(image.as_str(), interrupted)?
            .ok_or_else(|| {
                PublishError::Failed(format!(
                    "containerd namespace `{}` has no image {image}: build or import it there, \
                     as Pumpkin pulls none into local containerd",
                    self.reached.client.namespace()
                ))
            })?;
        let expected = Platform::linux_amd64();
        if info.platform != expected {
            return Err(PublishError::Failed(format!(
                "{image} is an image for {}, but local containerd runs {expected}: name an image \
                 for {expected}",
                info.platform
            )));
        }
        Ok(ImageRef::from(info.name))
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        let path = self
            .mount(path, SANDBOXD_PATH)
            .context("publishing `sandboxd` failed")?;
        Ok(SandboxdRef::from(String::from(path)))
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Local(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        Some(&self.assets)
    }
}

impl<'p> Prepared<'p> {
    fn live(
        provider: &'p Containerd,
        run: &RunTag,
        role: &Role,
        reference: &ImageRef,
    ) -> Result<Self, String> {
        let image = resolve_image(&provider.reached.client, reference.as_str())
            .map_err(|error| error.to_string())?;
        let cpus = cpus::shares(&provider.cpus, run, role)?;
        Ok(Self {
            service: provider,
            cpus,
            run: run.clone(),
            role: role.name.clone(),
            reference: reference.clone(),
            image: image.name,
            parent: image.chain_id,
            env: image.env,
            cwd: image.working_dir,
            logs: ensure_logs_dir(&provider.logs_dir)?,
        })
    }
}

fn resolve_image(client: &Client, reference: &str) -> Result<ImageInfo, PublishError> {
    let interrupted = || stdx::signal::caught().is_some();
    if let Some(info) = client.get_image_interruptible(reference, &interrupted)? {
        return Ok(info);
    }
    if reference.starts_with("sha256:")
        && let Some(info) = client.find_image_by_digest(reference, &interrupted)?
    {
        return Ok(info);
    }
    Err(PublishError::Failed(format!(
        "containerd namespace `{}` has no image `{reference}`",
        client.namespace()
    )))
}

fn ready(socket: &Path, namespace: &str, version: &Version, offers: Offers) -> Ready {
    let class = Class {
        offers,
        startup_seconds: STARTUP_SECONDS,
        usd_per_hour: None,
    };
    Ready {
        report: json!({
            "runtime": "containerd",
            "socket": socket.display().to_string(),
            "namespace": namespace,
            "version": version.version,
            "revision": version.revision,
            "platform": Platform::linux_amd64().to_string(),
        }),
        classes: BTreeMap::from([(HOST.class, class)]),
    }
}

fn host_memory_bytes() -> Result<NonZeroU64, String> {
    let meminfo = fs::read_to_string("/proc/meminfo").context("/proc/meminfo")?;
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let kib: u64 = rest
            .split_whitespace()
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or_else(|| format!("`/proc/meminfo` has unparseable `MemTotal` line `{line}`"))?;
        let bytes = kib.saturating_mul(1024);
        return NonZeroU64::new(bytes).ok_or_else(|| "`/proc/meminfo` reports 0 memory".to_owned());
    }
    Err("`/proc/meminfo` has no `MemTotal:` entry".to_owned())
}

fn ledger_id(socket: &Path, namespace: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hasher = Sha256::new();
    hasher.update(socket.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(namespace.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for &byte in &digest[..8] {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    format!("containerd-{hex}")
}

fn ensure_logs_dir(dir: &Path) -> Result<AbsolutePath, String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .context(dir.display())?;
    fs::set_permissions(dir, Permissions::from_mode(0o700)).context(dir.display())?;
    let canonical = dir.canonicalize().context(dir.display())?;
    let utf8 = canonical
        .to_str()
        .ok_or_else(|| format!("logs directory {} is not valid UTF-8", canonical.display()))?;
    AbsolutePath::try_from(utf8.to_owned()).context(canonical.display())
}

fn tail_log(path: &Path) -> Result<String, String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(format!("reading {}: {error}", path.display())),
    };
    let len = file.metadata().context(path.display())?.len();
    if len > CONSOLE_READ_CAP {
        file.seek(SeekFrom::End(-i64::try_from(CONSOLE_READ_CAP).unwrap_or(0)))
            .context(path.display())?;
    }
    let mut bytes = Vec::new();
    file.take(CONSOLE_READ_CAP)
        .read_to_end(&mut bytes)
        .context(path.display())?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(CONSOLE_TAIL_LINES);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

impl Prepare for Containerd {
    fn prepare<'p>(
        &'p self,
        run: &RunTag,
        role: &Role,
        image: &ImageRef,
    ) -> Result<Box<dyn Plan<'p> + 'p>, String> {
        Ok(Box::new(Prepared::live(self, run, role, image)?))
    }
}

impl Service for Containerd {
    fn connect(&self) -> Result<Connection<'_>, String> {
        let client = &self.reached.client;
        let path = client.socket();
        let stream = stdx::net::connect_unix(path).context(path.display())?;
        let handle = stream
            .try_clone()
            .context("watching the containerd socket")?;
        Ok(Connection {
            namespace: client.namespace(),
            source: Source::Socket(std::rc::Rc::new(handle)),
            stream: Box::new(stream),
        })
    }

    fn mount(&self, host: &Path, container: &str) -> Result<AbsolutePath, String> {
        let resolved = host.canonicalize().map_err(|error| {
            format!(
                "{} can't be mounted at {container}: {error}: name a path that exists",
                host.display()
            )
        })?;
        let Some(utf8) = resolved.to_str() else {
            return Err(format!(
                "{} can't be mounted at {container}: name a path of UTF-8",
                host.display()
            ));
        };
        AbsolutePath::try_from(utf8.to_owned())
            .map_err(|why| format!("{} can't be mounted at {container}: {why}", host.display()))
    }

    fn unlink(&self, path: &Path) -> Result<(), String> {
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result.context(path.display()),
        }
    }

    fn log(&self, id: &SandboxId, path: Option<PathBuf>) -> Result<String, String> {
        let path = path.unwrap_or_else(|| self.logs_dir.join(format!("{}.log", id.as_str())));
        tail_log(&path)
    }
}
