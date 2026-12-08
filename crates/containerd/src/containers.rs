//! Snapshots, container lifecycle, and task supervision over containerd's gRPC API.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::proto::{
    self, Any, Container, ContainerRuntime, CreateContainerRequest, CreateContainerResponse,
    CreateTaskRequest, CreateTaskResponse, DeleteContainerRequest, DeleteTaskRequest,
    DeleteTaskResponse, Empty, GetTaskRequest, GetTaskResponse, KillRequest, ListContainersRequest,
    ListContainersResponse, PrepareSnapshotRequest, PrepareSnapshotResponse, RemoveSnapshotRequest,
    StartRequest, StartResponse, TYPE_URL_OCI_SPEC, WaitRequest, WaitResponse,
};
use crate::spec::{ContainerSpec, build_oci_spec_json};
use crate::transport::{CALL_TIMEOUT, GrpcCode, Session, format_status, remaining};
use crate::{Mount, RUNTIME, SNAPSHOTTER};

const SIGKILL: u32 = 9;
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
// Writable overlayfs snapshot deletion can take minutes on large layers.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(600);

const PATH_SNAPSHOTS_PREPARE: &str = "/containerd.services.snapshots.v1.Snapshots/Prepare";
const PATH_SNAPSHOTS_REMOVE: &str = "/containerd.services.snapshots.v1.Snapshots/Remove";
const PATH_CONTAINERS_CREATE: &str = "/containerd.services.containers.v1.Containers/Create";
const PATH_CONTAINERS_LIST: &str = "/containerd.services.containers.v1.Containers/List";
const PATH_CONTAINERS_DELETE: &str = "/containerd.services.containers.v1.Containers/Delete";
const PATH_TASKS_CREATE: &str = "/containerd.services.tasks.v1.Tasks/Create";
const PATH_TASKS_START: &str = "/containerd.services.tasks.v1.Tasks/Start";
const PATH_TASKS_GET: &str = "/containerd.services.tasks.v1.Tasks/Get";
const PATH_TASKS_WAIT: &str = "/containerd.services.tasks.v1.Tasks/Wait";
const PATH_TASKS_KILL: &str = "/containerd.services.tasks.v1.Tasks/Kill";
const PATH_TASKS_DELETE: &str = "/containerd.services.tasks.v1.Tasks/Delete";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunConfig {
    pub id: String,
    pub image: String,
    /// Unpacked image OCI `ChainID` used as the `overlayfs` parent snapshot key.
    pub parent_chain_id: String,
    pub labels: BTreeMap<String, String>,
    pub spec: ContainerSpec,
    /// Absolute host path where the shim appends stdout and stderr (`file://`).
    pub log_path: PathBuf,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerSummary {
    pub id: String,
    pub image: String,
    pub labels: BTreeMap<String, String>,
    pub snapshot_key: String,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskStatus {
    pub id: String,
    pub pid: u32,
    pub state: TaskState,
    pub exit_status: u32,
}

fn prepare_snapshot(
    session: &mut Session<'_>,
    key: &str,
    parent_chain_id: &str,
    deadline: Instant,
) -> Result<Vec<Mount>, String> {
    let _ = remaining(deadline, "preparing snapshot")?;
    let response: PrepareSnapshotResponse = session
        .unary(
            PATH_SNAPSHOTS_PREPARE,
            &PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.to_owned(),
                parent: parent_chain_id.to_owned(),
                labels: BTreeMap::new(),
            },
            Some(deadline),
        )
        .map_err(|status| format_status(&format!("preparing snapshot `{key}`"), &status))?;

    Ok(response
        .mounts
        .into_iter()
        .map(|mount| Mount {
            kind: mount.r#type,
            source: mount.source,
            target: mount.target,
            options: mount.options,
        })
        .collect())
}

fn remove_snapshot(session: &mut Session<'_>, key: &str) -> Result<(), String> {
    let result: Result<Empty, _> = session.unary(
        PATH_SNAPSHOTS_REMOVE,
        &RemoveSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: key.to_owned(),
        },
        Some(Instant::now() + REMOVE_TIMEOUT),
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(
            &format!("removing snapshot `{key}`"),
            &status,
        )),
    }
}

pub(crate) fn create_and_start(
    socket: &Path,
    namespace: &str,
    config: &RunConfig,
) -> Result<(), String> {
    if config.id.is_empty() {
        return Err("the container ID is empty: name a unique container ID".to_owned());
    }
    let log_uri = file_stdio_uri(&config.log_path)?;
    let mut spec_input = config.spec.clone();
    if spec_input.cgroups_path.is_none() {
        spec_input.cgroups_path = Some(format!("/{namespace}/{}", config.id));
    }
    let spec_json = build_oci_spec_json(&spec_input)?;

    let deadline = Instant::now() + config.timeout.unwrap_or(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status(&format!("preparing snapshot `{}`", config.id), &status))?;
    let mounts = prepare_snapshot(&mut session, &config.id, &config.parent_chain_id, deadline)?;

    if let Err(error) = create_container(&mut session, config, spec_json, deadline) {
        drop(session);
        return Err(rollback(socket, namespace, &config.id, error));
    }
    if let Err(error) = create_task(&mut session, &config.id, mounts, &log_uri, deadline) {
        drop(session);
        return Err(rollback(socket, namespace, &config.id, error));
    }
    if let Err(error) = start_task(&mut session, &config.id, deadline) {
        drop(session);
        return Err(rollback(socket, namespace, &config.id, error));
    }
    Ok(())
}

fn create_container(
    session: &mut Session<'_>,
    config: &RunConfig,
    spec_json: Vec<u8>,
    deadline: Instant,
) -> Result<(), String> {
    let _ = remaining(deadline, "creating container")?;
    let container = Container {
        id: config.id.clone(),
        labels: config.labels.clone(),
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
    let _: CreateContainerResponse = session
        .unary(
            PATH_CONTAINERS_CREATE,
            &CreateContainerRequest {
                container: Some(container),
            },
            Some(deadline),
        )
        .map_err(|status| format_status(&format!("creating container `{}`", config.id), &status))?;
    Ok(())
}

fn create_task(
    session: &mut Session<'_>,
    id: &str,
    mounts: Vec<Mount>,
    log_uri: &str,
    deadline: Instant,
) -> Result<(), String> {
    let _ = remaining(deadline, "creating task")?;
    let rootfs = mounts
        .into_iter()
        .map(|mount| proto::Mount {
            r#type: mount.kind,
            source: mount.source,
            target: mount.target,
            options: mount.options,
        })
        .collect();
    let _: CreateTaskResponse = session
        .unary(
            PATH_TASKS_CREATE,
            &CreateTaskRequest {
                container_id: id.to_owned(),
                rootfs,
                stdin: String::new(),
                stdout: log_uri.to_owned(),
                stderr: log_uri.to_owned(),
                terminal: false,
                checkpoint: None,
                options: None,
                runtime_path: String::new(),
            },
            Some(deadline),
        )
        .map_err(|status| format_status(&format!("creating task `{id}`"), &status))?;
    Ok(())
}

fn start_task(session: &mut Session<'_>, id: &str, deadline: Instant) -> Result<(), String> {
    let _ = remaining(deadline, "starting task")?;
    let _: StartResponse = session
        .unary(
            PATH_TASKS_START,
            &StartRequest {
                container_id: id.to_owned(),
                exec_id: String::new(),
            },
            Some(deadline),
        )
        .map_err(|status| format_status(&format!("starting task `{id}`"), &status))?;
    Ok(())
}

fn rollback(socket: &Path, namespace: &str, id: &str, message: String) -> String {
    match kill_and_remove(socket, namespace, id) {
        Ok(()) => message,
        Err(err) => format!("{message}; cleanup failed: {err}"),
    }
}

/// Encodes an absolute host log file path as a `file://` URI for containerd's shim stdio.
///
/// Percent-encodes every byte outside `/` and RFC 3986 unreserved characters so `url.Parse` in
/// `containerd-shim-runc-v2` recovers the exact filesystem path:
/// <https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/cmd/containerd-shim-runc-v2/process/io.go#L110-L122>.
pub fn file_stdio_uri(path: &std::path::Path) -> Result<String, String> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if !path.is_absolute() {
        return Err(format!(
            "container log path `{}` is not absolute: pass an absolute path",
            path.display()
        ));
    }
    let utf8 = path
        .to_str()
        .ok_or_else(|| format!("container log path `{}` is not valid UTF-8", path.display()))?;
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
    Ok(uri)
}

pub(crate) fn list_containers(
    socket: &Path,
    namespace: &str,
    filter: &str,
) -> Result<Vec<ContainerSummary>, String> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status("listing containers", &status))?;
    let filters = if filter.is_empty() {
        Vec::new()
    } else {
        vec![filter.to_owned()]
    };
    let response: ListContainersResponse = session
        .unary(
            PATH_CONTAINERS_LIST,
            &ListContainersRequest { filters },
            Some(deadline),
        )
        .map_err(|status| format_status("listing containers", &status))?;

    Ok(response
        .containers
        .into_iter()
        .map(|container| ContainerSummary {
            id: container.id,
            image: container.image,
            labels: container.labels,
            snapshot_key: container.snapshot_key,
        })
        .collect())
}

pub(crate) fn task_status(
    socket: &Path,
    namespace: &str,
    id: &str,
) -> Result<Option<TaskStatus>, String> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status(&format!("inspecting task `{id}`"), &status))?;
    task_status_on(&mut session, id, deadline)
}

fn task_status_on(
    session: &mut Session<'_>,
    id: &str,
    deadline: Instant,
) -> Result<Option<TaskStatus>, String> {
    let response: GetTaskResponse = match session.unary(
        PATH_TASKS_GET,
        &GetTaskRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
        Some(deadline),
    ) {
        Ok(resp) => resp,
        Err(status) if status.code() == Some(GrpcCode::NotFound) => return Ok(None),
        Err(status) => return Err(format_status(&format!("inspecting task `{id}`"), &status)),
    };
    Ok(response.process.map(|process| TaskStatus {
        id: process.container_id,
        pid: process.pid,
        state: TaskState::from_proto(process.status),
        exit_status: process.exit_status,
    }))
}

pub(crate) fn wait_task(
    socket: &Path,
    namespace: &str,
    id: &str,
    timeout: Option<Duration>,
) -> Result<u32, String> {
    let deadline = timeout.map(|d| Instant::now() + d);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("waiting on task `{id}`"), &status))?;
    let response: WaitResponse = session
        .unary(
            PATH_TASKS_WAIT,
            &WaitRequest {
                container_id: id.to_owned(),
                exec_id: String::new(),
            },
            deadline,
        )
        .map_err(|status| format_status(&format!("waiting on task `{id}`"), &status))?;
    Ok(response.exit_status)
}

pub(crate) fn kill_and_remove(socket: &Path, namespace: &str, id: &str) -> Result<(), String> {
    let mut session = Session::connect(socket, namespace, Some(Instant::now() + CALL_TIMEOUT))
        .map_err(|status| format_status(&format!("inspecting task `{id}`"), &status))?;
    if let Some(status) = task_status_on(&mut session, id, Instant::now() + CALL_TIMEOUT)? {
        if matches!(
            status.state,
            TaskState::Running | TaskState::Paused | TaskState::Pausing
        ) {
            kill_task(&mut session, id)?;
            wait_killed_task(&mut session, id)?;
        }
        delete_task(&mut session, id)?;
    }
    delete_container(&mut session, id)?;
    remove_snapshot(&mut session, id)
}

fn kill_task(session: &mut Session<'_>, id: &str) -> Result<(), String> {
    let result: Result<Empty, _> = session.unary(
        PATH_TASKS_KILL,
        &KillRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
            signal: SIGKILL,
            all: true,
        },
        Some(Instant::now() + CALL_TIMEOUT),
    );
    match result {
        Ok(_) => Ok(()),
        Err(status)
            if matches!(
                status.code(),
                Some(GrpcCode::NotFound | GrpcCode::FailedPrecondition)
            ) =>
        {
            Ok(())
        }
        Err(status) => Err(format_status(&format!("killing task `{id}`"), &status)),
    }
}

fn wait_killed_task(session: &mut Session<'_>, id: &str) -> Result<(), String> {
    let result: Result<WaitResponse, _> = session.unary(
        PATH_TASKS_WAIT,
        &WaitRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
        Some(Instant::now() + KILL_WAIT_TIMEOUT),
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(
            &format!("waiting for killed task `{id}`"),
            &status,
        )),
    }
}

fn delete_task(session: &mut Session<'_>, id: &str) -> Result<(), String> {
    let result: Result<DeleteTaskResponse, _> = session.unary(
        PATH_TASKS_DELETE,
        &DeleteTaskRequest {
            container_id: id.to_owned(),
        },
        Some(Instant::now() + CALL_TIMEOUT),
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(&format!("deleting task `{id}`"), &status)),
    }
}

fn delete_container(session: &mut Session<'_>, id: &str) -> Result<(), String> {
    let result: Result<Empty, _> = session.unary(
        PATH_CONTAINERS_DELETE,
        &DeleteContainerRequest { id: id.to_owned() },
        Some(Instant::now() + REMOVE_TIMEOUT),
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(
            &format!("deleting container `{id}`"),
            &status,
        )),
    }
}
