use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fmt, fs};

use stdx::{Deadline, WaitError};

use crate::containers::{
    ContainerSummary, Creation, RunConfig, TaskState, confirm_on, linux as containers,
};
use crate::images::{self, ImageInfo, ListedImage, PullAuth};
use crate::proto::{Empty, VersionResponse};
use crate::transport::{CALL_TIMEOUT, Session, format_status, parse_namespace};

const PATH_VERSION: &str = "/containerd.services.version.v1.Version/Version";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const SELF_CGROUP_PATH: &str = "/proc/self/cgroup";
const SELF_STATUS_PATH: &str = "/proc/self/status";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub version: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: Option<String>,
}

impl Platform {
    pub fn linux_amd64() -> Self {
        Self {
            os: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            variant: None,
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.variant {
            Some(variant) if !variant.is_empty() => {
                write!(f, "{}/{}/{variant}", self.os, self.architecture)
            }
            _ => write!(f, "{}/{}", self.os, self.architecture),
        }
    }
}

/// Synchronous containerd gRPC client bound to one Unix socket and namespace.
#[derive(Clone, Debug)]
pub struct Client {
    socket: PathBuf,
    namespace: String,
    version: Version,
}

impl Client {
    /// Connects to containerd at `socket` in `namespace` and checks reachability via `Version`.
    pub fn connect(socket: &Path, namespace: &str) -> Result<Self, String> {
        Self::open(socket, namespace, None).map_err(|error| error.to_string())
    }

    pub fn connect_interruptible(
        socket: &Path,
        namespace: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Self, WaitError> {
        Self::open(socket, namespace, Some(interrupted))
    }

    fn open(
        socket: &Path,
        namespace: &str,
        interrupted: Option<&dyn Fn() -> bool>,
    ) -> Result<Self, WaitError> {
        let valid_namespace = parse_namespace(namespace)?;
        let deadline = Deadline::after(CALL_TIMEOUT);
        let mut session = Session::dial(socket, &valid_namespace, deadline, interrupted)
            .map_err(|error| match error {
                crate::transport::GrpcError::Transport(why) => WaitError::Failed(format!(
                    "{why}: check that containerd is running and that this user can access its socket"
                )),
                other => other.waiting("connecting to containerd"),
            })?;
        let response: VersionResponse = session
            .unary(PATH_VERSION, &Empty {}, deadline)
            .map_err(|status| status.waiting("querying containerd version"))?;
        let version = Version {
            version: response.version,
            revision: response.revision,
        };
        Ok(Self {
            socket: socket.to_owned(),
            namespace: valid_namespace,
            version,
        })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn version(&self) -> &Version {
        &self.version
    }

    /// Reads an image's manifest and config, returning `None` if absent and rejecting index
    /// manifests.
    pub fn get_image(&self, name: &str) -> Result<Option<ImageInfo>, String> {
        images::get_image(&self.socket, &self.namespace, name, None)
            .map_err(|error| error.to_string())
    }

    pub fn get_image_interruptible(
        &self,
        name: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Option<ImageInfo>, WaitError> {
        images::get_image(&self.socket, &self.namespace, name, Some(interrupted))
    }

    /// Finds an image by target manifest `digest`, returning `None` if absent and rejecting index
    /// manifests.
    pub fn find_image_by_digest(
        &self,
        digest: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Option<ImageInfo>, WaitError> {
        images::find_image_by_digest(&self.socket, &self.namespace, digest, interrupted)
    }

    pub fn list_images(&self) -> Result<Vec<ListedImage>, String> {
        images::list_images(&self.socket, &self.namespace)
    }

    /// Synchronously deletes an image (`sync = true`), succeeding if already absent.
    pub fn delete_image(&self, name: &str) -> Result<(), String> {
        images::delete_image(&self.socket, &self.namespace, name)
    }

    /// Pulls and unpacks an OCI image into `overlayfs` via Transfer + Streaming within `timeout`.
    pub fn pull_image(
        &self,
        reference: &str,
        platform: &Platform,
        auth: Option<&PullAuth>,
        plain_http: bool,
        timeout: Duration,
    ) -> Result<ImageInfo, String> {
        images::pull_image(
            &self.socket,
            &self.namespace,
            reference,
            platform,
            auth,
            plain_http,
            timeout,
        )
    }

    /// Checks each surviving resource's labels before removal. Only the container
    /// can designate a log file, which is unlinked after its task has stopped.
    pub fn remove_checked(
        &self,
        id: &str,
        log_if_owned: impl Fn(
            &std::collections::BTreeMap<String, String>,
        ) -> Result<Option<PathBuf>, String>,
    ) -> Result<(), String> {
        containers::remove_checked(&self.socket, &self.namespace, id, log_if_owned)
    }

    /// Start one container with a temporary snapshot lease. Only an acknowledged
    /// container creation authorizes rollback after a later failure.
    pub fn create_and_start(&self, config: &RunConfig) -> Result<(), String> {
        containers::create_and_start(&self.socket, &self.namespace, config)
    }

    /// Check the resource's ID and ownership against the last durable checkpoint.
    /// A container checkpoint permits clearing the pending task label.
    /// Save confirmation before deletion.
    pub fn confirm(
        &self,
        id: &str,
        operation: Creation,
        owner_label: &str,
        owner: &str,
    ) -> Result<(), String> {
        let by = Deadline::after(CALL_TIMEOUT);
        let mut session = Session::connect(&self.socket, &self.namespace, by)
            .map_err(|why| format_status(&format!("checking creation of `{id}`"), &why))?;
        confirm_on(&mut session, id, operation, owner_label, owner, by)
    }

    /// Includes IDs whose lease or snapshot was published before the container.
    pub fn list_owned(&self, filter: &str) -> Result<Vec<String>, String> {
        containers::list_owned(&self.socket, &self.namespace, filter)
    }

    pub fn list_containers(&self, filter: &str) -> Result<Vec<ContainerSummary>, String> {
        containers::list_containers(&self.socket, &self.namespace, filter)
    }

    /// Returns container `id`'s init task status, mapping `NotFound` to `Ok(None)`.
    pub fn task_status(&self, id: &str) -> Result<Option<TaskState>, String> {
        containers::task_status(&self.socket, &self.namespace, id)
    }

    pub fn wait_task(&self, id: &str, timeout: Duration) -> Result<u32, String> {
        containers::wait_task(&self.socket, &self.namespace, id, timeout)
    }

    /// Idempotently kills and removes container `id`, its task, and its snapshot.
    pub fn kill_and_remove(&self, id: &str) -> Result<(), String> {
        containers::kill_and_remove(&self.socket, &self.namespace, id)
    }
}

/// Checks cgroup v2 (`cpu`, `memory`, `pids`, optional `cpuset`) and `memory.swap.max`.
pub fn check_cgroup_v2(require_cpuset: bool) -> Result<(), String> {
    let self_cgroup = fs::read_to_string(SELF_CGROUP_PATH).map_err(|error| {
        format!("reading {SELF_CGROUP_PATH} failed: {error}: Linux cgroup v2 is required")
    })?;
    check_cgroup_v2_in(Path::new(CGROUP_ROOT), &self_cgroup, require_cpuset)
}

/// Path-injected [`check_cgroup_v2`] for tests.
pub fn check_cgroup_v2_in(
    cgroup_root: &Path,
    self_cgroup_text: &str,
    require_cpuset: bool,
) -> Result<(), String> {
    let controllers_path = cgroup_root.join("cgroup.controllers");
    let raw = fs::read_to_string(&controllers_path).map_err(|error| {
        format!(
            "reading {} failed ({error}): host must run the Linux cgroup v2 unified hierarchy",
            controllers_path.display()
        )
    })?;
    let available: BTreeSet<&str> = raw.split_whitespace().collect();
    let mut required = vec!["cpu", "memory", "pids"];
    if require_cpuset {
        required.push("cpuset");
    }
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|controller| !available.contains(controller))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{} lacks required cgroup v2 controllers: {}: enable them on the host cgroup hierarchy",
            controllers_path.display(),
            missing.join(", ")
        ));
    }

    if !has_swap_accounting(cgroup_root, self_cgroup_text) {
        return Err(format!(
            "cgroup v2 swap accounting (`memory.swap.max`) is unavailable under {}: enable kernel \
             memory swap accounting (`CONFIG_MEMCG_SWAP` / `swapaccount=1`)",
            cgroup_root.display()
        ));
    }
    Ok(())
}

fn has_swap_accounting(cgroup_root: &Path, self_cgroup_text: &str) -> bool {
    let relative = self_cgroup_text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim().trim_start_matches('/'))
        .unwrap_or_default();

    if !relative.is_empty() && cgroup_root.join(relative).join("memory.swap.max").exists() {
        return true;
    }
    if cgroup_root.join("memory.swap.max").exists() {
        return true;
    }
    // Root cgroup `/` omits `memory.swap.max` on Linux; check any immediate child cgroup directory.
    let Ok(entries) = fs::read_dir(cgroup_root) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.path().join("memory.swap.max").exists())
}

/// Checks `/proc/self/status` for kernel `seccomp` support.
pub fn check_seccomp() -> Result<(), String> {
    let status = fs::read_to_string(SELF_STATUS_PATH).map_err(|error| {
        format!("reading {SELF_STATUS_PATH} failed: {error}: Linux kernel seccomp is required")
    })?;
    check_seccomp_in(&status)
}

/// Input-injected [`check_seccomp`] for tests.
pub fn check_seccomp_in(proc_status: &str) -> Result<(), String> {
    let has_seccomp = proc_status.lines().any(|line| {
        line.strip_prefix("Seccomp:")
            .is_some_and(|rest| !rest.trim().is_empty())
    });
    if !has_seccomp {
        return Err(
            "kernel seccomp support is unavailable (`/proc/self/status` has no `Seccomp:` field): \
             run on a Linux kernel built with `CONFIG_SECCOMP` and `CONFIG_SECCOMP_FILTER`"
                .to_owned(),
        );
    }
    Ok(())
}
