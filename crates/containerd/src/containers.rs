//! Snapshots, container lifecycle, and task supervision over containerd's gRPC API.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use schema::ir::AbsolutePath;

use crate::h2::Stream;
use crate::proto::{
    self, Any, Container, ContainerRuntime, CreateContainerRequest, CreateContainerResponse,
    CreateLeaseRequest, CreateLeaseResponse, CreateTaskRequest, CreateTaskResponse,
    DeleteLeaseRequest, Empty, FieldMask, ListContainersRequest, ListContainersResponse,
    PrepareSnapshotRequest, PrepareSnapshotResponse, StartRequest, StartResponse,
    TYPE_URL_OCI_SPEC, UpdateContainerRequest,
};
use crate::rpc::{self, Call, Reply};
use crate::spec::{ContainerSpec, build_oci_spec_json};
use crate::transport::{GrpcCode, GrpcError, Session, format_status};
use crate::{RUNTIME, SNAPSHOTTER};

pub(crate) mod create;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) mod linux;
pub(crate) mod ownership;
pub(crate) mod remove;
pub use ownership::Creation;
pub(crate) use ownership::{confirm_on, list_owned_on};

pub(crate) const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
// Matches containerd's default 24-hour GC expiration safety net for client leases:
// https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/client/lease.go#L39-L42
const LEASE_TTL: Duration = Duration::from_hours(24);
const LABEL_GC_EXPIRE: &str = "containerd.io/gc.expire";
const CONTAINER_LABEL: &str = "pumpkin.container";
const PENDING_LABEL: &str = "pumpkin.task.pending";
// Writable overlayfs snapshot deletion can take minutes on large layers.
pub(crate) const REMOVE_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) const PATH_LEASES_CREATE: &str = "/containerd.services.leases.v1.Leases/Create";
pub(crate) const PATH_LEASES_LIST: &str = "/containerd.services.leases.v1.Leases/List";
pub(crate) const PATH_LEASES_DELETE: &str = "/containerd.services.leases.v1.Leases/Delete";
pub(crate) const PATH_SNAPSHOTS_PREPARE: &str =
    "/containerd.services.snapshots.v1.Snapshots/Prepare";
pub(crate) const PATH_SNAPSHOTS_LIST: &str = "/containerd.services.snapshots.v1.Snapshots/List";
pub(crate) const PATH_SNAPSHOTS_STAT: &str = "/containerd.services.snapshots.v1.Snapshots/Stat";
pub(crate) const PATH_SNAPSHOTS_REMOVE: &str = "/containerd.services.snapshots.v1.Snapshots/Remove";
pub(crate) const PATH_CONTAINERS_CREATE: &str =
    "/containerd.services.containers.v1.Containers/Create";
pub(crate) const PATH_CONTAINERS_GET: &str = "/containerd.services.containers.v1.Containers/Get";
pub(crate) const PATH_CONTAINERS_UPDATE: &str =
    "/containerd.services.containers.v1.Containers/Update";
pub(crate) const PATH_CONTAINERS_LIST: &str = "/containerd.services.containers.v1.Containers/List";
pub(crate) const PATH_CONTAINERS_DELETE: &str =
    "/containerd.services.containers.v1.Containers/Delete";
pub(crate) const PATH_TASKS_CREATE: &str = "/containerd.services.tasks.v1.Tasks/Create";
pub(crate) const PATH_TASKS_START: &str = "/containerd.services.tasks.v1.Tasks/Start";
pub(crate) const PATH_TASKS_GET: &str = "/containerd.services.tasks.v1.Tasks/Get";
pub(crate) const PATH_TASKS_WAIT: &str = "/containerd.services.tasks.v1.Tasks/Wait";
pub(crate) const PATH_TASKS_KILL: &str = "/containerd.services.tasks.v1.Tasks/Kill";
pub(crate) const PATH_TASKS_DELETE: &str = "/containerd.services.tasks.v1.Tasks/Delete";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunConfig {
    pub id: String,
    pub image: String,
    /// Unpacked image OCI `ChainID` used as the `overlayfs` parent snapshot key.
    pub parent_chain_id: String,
    pub labels: BTreeMap<String, String>,
    pub spec: ContainerSpec,
    /// Absolute host path where the shim appends stdout and stderr (`file://`).
    pub log_path: AbsolutePath,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerSummary {
    pub id: String,
    pub labels: BTreeMap<String, String>,
}

/// `containerd.v1.types.Status` task states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Unknown,
    Created,
    Running,
    Stopped,
    Paused,
    Pausing,
}

impl TaskState {
    fn from_proto(value: i32) -> Self {
        match value {
            1 => Self::Created,
            2 => Self::Running,
            3 => Self::Stopped,
            4 => Self::Paused,
            5 => Self::Pausing,
            _ => Self::Unknown,
        }
    }
}

fn lease_expiry_rfc3339(now: Timestamp) -> String {
    let now = Timestamp::from_second(now.as_second()).unwrap_or(Timestamp::MAX);
    now.saturating_add(LEASE_TTL)
        .unwrap_or(Timestamp::MAX)
        .to_string()
}

pub type Labels = BTreeMap<String, String>;

fn lease_call(id: &str, labels: &Labels, now: Timestamp) -> Call {
    let mut metadata = labels.clone();
    metadata.insert(LABEL_GC_EXPIRE.to_owned(), lease_expiry_rfc3339(now));
    Call::new(
        PATH_LEASES_CREATE,
        &CreateLeaseRequest {
            id: id.to_owned(),
            labels: metadata,
        },
    )
}

fn lease_created(reply: Reply, id: &str, labels: &Labels) -> Result<String, String> {
    let response: CreateLeaseResponse = rpc::decode(reply, PATH_LEASES_CREATE)
        .map_err(|status| format_status("creating containerd lease", &status))?;
    let lease = response
        .lease
        .filter(|lease| !lease.id.is_empty())
        .ok_or_else(|| {
            "creating containerd lease failed: response contained no lease ID".to_owned()
        })?;
    if !id.is_empty()
        && (lease.id != id
            || !labels
                .iter()
                .all(|(key, value)| lease.labels.get(key) == Some(value)))
    {
        return Err(format!(
            "creating lease `{id}` returned a different ID or owner"
        ));
    }
    let lease_id = lease.id;
    if lease_id.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(format!(
            "creating containerd lease failed: lease ID `{}` is not valid ASCII gRPC metadata",
            lease_id.escape_debug()
        ));
    }
    Ok(lease_id)
}

pub(crate) fn delete_lease_call(id: &str) -> Call {
    Call::new(
        PATH_LEASES_DELETE,
        &DeleteLeaseRequest {
            id: id.to_owned(),
            sync: false,
        },
    )
}

fn lease_deleted(reply: Reply) -> Result<(), GrpcError> {
    match rpc::decode::<Empty>(reply, PATH_LEASES_DELETE) {
        Ok(_) => Ok(()),
        Err(err) if err.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(err) => Err(err),
    }
}

fn prepare_call(key: &str, parent: String, labels: Labels) -> Call {
    Call::new(
        PATH_SNAPSHOTS_PREPARE,
        &PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: key.to_owned(),
            parent,
            labels,
        },
    )
}

fn snapshot_prepared(reply: Reply, key: &str) -> Result<Vec<proto::Mount>, String> {
    let response: PrepareSnapshotResponse = rpc::decode(reply, PATH_SNAPSHOTS_PREPARE)
        .map_err(|status| format_status(&format!("preparing snapshot `{key}`"), &status))?;

    Ok(response.mounts)
}

fn spec(namespace: &str, config: &RunConfig, labels: &Labels) -> Result<Vec<u8>, String> {
    // A lease accepts IDs and labels that Containers/Create rejects, leaving
    // no container for cleanup to confirm.
    const MAX_ID_BYTES: usize = 76;
    const LABEL_BYTES: usize = 4096;
    if config.id.len() > MAX_ID_BYTES
        || config
            .id
            .split(['.', '_', '-'])
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    {
        return Err(format!(
            "invalid container ID `{}`: use at most {MAX_ID_BYTES} bytes of ASCII letters and digits with single '.', '_' or '-' separators",
            config.id
        ));
    }
    for (key, value) in labels {
        let size = key.len() + value.len();
        if size > LABEL_BYTES {
            return Err(format!(
                "container `{}` has a {size}-byte label: containerd allows at most {LABEL_BYTES} \
                 bytes for a key and value together",
                config.id
            ));
        }
    }
    let mut spec_input = config.spec.clone();
    if spec_input.cgroups_path.is_none() {
        spec_input.cgroups_path = Some(format!("/{namespace}/{}", config.id));
    }
    build_oci_spec_json(&spec_input)
}

fn clear_pending_call(id: &str) -> Call {
    let request = UpdateContainerRequest {
        container: Some(Container {
            id: id.to_owned(),
            labels: Labels::from([(PENDING_LABEL.to_owned(), String::new())]),
            ..Container::default()
        }),
        update_mask: Some(FieldMask {
            paths: vec![format!("labels.{PENDING_LABEL}")],
        }),
    };
    Call::new(PATH_CONTAINERS_UPDATE, &request)
}

fn pending_cleared(reply: Reply, id: &str) -> Result<(), String> {
    let _: Empty = rpc::decode(reply, PATH_CONTAINERS_UPDATE)
        .map_err(|why| format_status(&format!("recording task creation for `{id}`"), &why))?;
    Ok(())
}

fn container_call(config: &RunConfig, spec_json: Vec<u8>, labels: Labels) -> Call {
    let container = Container {
        id: config.id.clone(),
        labels,
        image: config.image.clone(),
        runtime: Some(ContainerRuntime {
            name: RUNTIME.to_owned(),
            options: None,
        }),
        spec: Some(Any {
            type_url: TYPE_URL_OCI_SPEC.to_owned(),
            value: spec_json,
        }),
        snapshotter: SNAPSHOTTER.to_owned(),
        snapshot_key: config.id.clone(),
        created_at: None,
        updated_at: None,
        extensions: BTreeMap::new(),
        sandbox: String::new(),
    };
    Call::new(
        PATH_CONTAINERS_CREATE,
        &CreateContainerRequest {
            container: Some(container),
        },
    )
}

fn container_created(reply: Reply, id: &str) -> Result<(), String> {
    let _: CreateContainerResponse = rpc::decode(reply, PATH_CONTAINERS_CREATE)
        .map_err(|status| format_status(&format!("creating container `{id}`"), &status))?;
    Ok(())
}

fn task_call(id: &str, rootfs: Vec<proto::Mount>, log_uri: String) -> Call {
    Call::new(
        PATH_TASKS_CREATE,
        &CreateTaskRequest {
            container_id: id.to_owned(),
            rootfs,
            stdin: String::new(),
            stdout: log_uri.clone(),
            stderr: log_uri,
            terminal: false,
            checkpoint: None,
            options: None,
            runtime_path: String::new(),
        },
    )
}

fn task_created(reply: Reply, id: &str) -> Result<(), GrpcError> {
    let task: CreateTaskResponse = rpc::decode(reply, PATH_TASKS_CREATE)?;
    if task.container_id != id {
        return Err(GrpcError::Transport(format!(
            "creating task `{id}` did not return the requested task"
        )));
    }
    Ok(())
}

fn start_call(id: &str) -> Call {
    Call::new(
        PATH_TASKS_START,
        &StartRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
    )
}

fn task_started(reply: Reply, id: &str) -> Result<(), String> {
    let _: StartResponse = rpc::decode(reply, PATH_TASKS_START)
        .map_err(|status| format_status(&format!("starting task `{id}`"), &status))?;
    Ok(())
}

/// Encodes an absolute host log file path as a `file://` URI for containerd's shim stdio.
///
/// Percent-encodes every byte outside `/` and
/// [RFC 3986](https://www.rfc-editor.org/rfc/rfc3986.html#section-2.3) unreserved characters so
/// `url.Parse` in `containerd-shim-runc-v2` recovers the exact filesystem path:
/// <https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/cmd/containerd-shim-runc-v2/process/io.go#L110-L122>.
pub fn file_stdio_uri(path: &AbsolutePath) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let utf8 = path.as_str();
    let mut uri = String::with_capacity("file://".len() + utf8.len());
    uri.push_str("file://");
    for &byte in utf8.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    uri
}

pub(crate) fn remove_checked_on<S: Stream>(
    session: &mut Session<'_, S>,
    id: &str,
    log_if_owned: impl Fn(&Labels) -> Result<Option<PathBuf>, String>,
    unlink: impl Fn(&Path) -> Result<(), String>,
    by: S::Deadline,
    kill_by: impl Fn() -> S::Deadline,
) -> Result<(), String> {
    drive(
        session,
        remove::Remove::new(id),
        log_if_owned,
        unlink,
        by,
        kill_by,
    )
}

fn drive<S: Stream>(
    session: &mut Session<'_, S>,
    mut removal: remove::Remove,
    log_if_owned: impl Fn(&Labels) -> Result<Option<PathBuf>, String>,
    unlink: impl Fn(&Path) -> Result<(), String>,
    by: S::Deadline,
    kill_by: impl Fn() -> S::Deadline,
) -> Result<(), String> {
    use remove::Step;
    loop {
        match removal.step() {
            Step::Send(call) => removal.replied(session.send(call, by)),
            Step::WaitKilled(call) => removal.replied(session.send(call, kill_by())),
            Step::Check(labels) => {
                let result = log_if_owned(labels);
                removal.checked(result);
            }
            Step::Unlink(log) => {
                let result = unlink(log);
                removal.unlinked(result);
            }
            Step::Done(result) => return result,
        }
    }
}

pub(crate) fn containers_call(filter: &str) -> Call {
    let filters = if filter.is_empty() {
        Vec::new()
    } else {
        vec![filter.to_owned()]
    };
    list_call(filters)
}

fn list_call(filters: Vec<String>) -> Call {
    Call::new(PATH_CONTAINERS_LIST, &ListContainersRequest { filters })
}

pub(crate) fn listed(reply: Reply) -> Result<Vec<ContainerSummary>, String> {
    let response: ListContainersResponse = rpc::decode(reply, PATH_CONTAINERS_LIST)
        .map_err(|status| format_status("listing containers", &status))?;

    Ok(response
        .containers
        .into_iter()
        .map(|container| ContainerSummary {
            id: container.id,
            labels: container.labels,
        })
        .collect())
}
