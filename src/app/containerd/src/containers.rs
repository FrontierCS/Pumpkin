//! Snapshots, container lifecycle, and task supervision over containerd's gRPC API.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use jiff::Timestamp;
use rustix::process::Signal;
use schema::ir::AbsolutePath;
use stdx::{Context as _, Deadline};

use crate::proto::{
    self, Any, Container, ContainerRuntime, CreateContainerRequest, CreateContainerResponse,
    CreateLeaseRequest, CreateLeaseResponse, CreateTaskRequest, CreateTaskResponse,
    DeleteContainerRequest, DeleteLeaseRequest, DeleteTaskRequest, DeleteTaskResponse, Empty,
    GetTaskRequest, GetTaskResponse, KillRequest, ListContainersRequest, ListContainersResponse,
    PrepareSnapshotRequest, PrepareSnapshotResponse, SnapshotKey, StartRequest, StartResponse,
    TYPE_URL_OCI_SPEC, WaitRequest, WaitResponse,
};
use crate::spec::{ContainerSpec, build_oci_spec_json};
use crate::transport::{CALL_TIMEOUT, GrpcCode, GrpcError, Session, format_status};
use crate::{RUNTIME, SNAPSHOTTER};

const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const LEASE_DELETE_TIMEOUT: Duration = Duration::from_secs(30);
// Matches containerd's default 24-hour GC expiration safety net for client leases:
// https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/client/lease.go#L39-L42
const LEASE_TTL: Duration = Duration::from_hours(24);
const LABEL_GC_EXPIRE: &str = "containerd.io/gc.expire";
// Writable overlayfs snapshot deletion can take minutes on large layers.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(600);

const PATH_LEASES_CREATE: &str = "/containerd.services.leases.v1.Leases/Create";
const PATH_LEASES_DELETE: &str = "/containerd.services.leases.v1.Leases/Delete";
const PATH_SNAPSHOTS_PREPARE: &str = "/containerd.services.snapshots.v1.Snapshots/Prepare";
const PATH_SNAPSHOTS_STAT: &str = "/containerd.services.snapshots.v1.Snapshots/Stat";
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

#[derive(Clone, Debug)]
pub struct RunConfig {
    pub id: String,
    pub image: String,
    /// Unpacked image OCI `ChainID` used as the `overlayfs` parent snapshot key.
    pub parent_chain_id: String,
    pub labels: BTreeMap<String, String>,
    pub spec: ContainerSpec,
    /// Absolute host path where the shim appends stdout and stderr (`file://`).
    pub log_path: AbsolutePath,
    pub deadline: Deadline,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskStatus {
    pub id: String,
    pub pid: u32,
    pub state: TaskState,
    pub exit_status: u32,
}

fn lease_expiry_rfc3339() -> String {
    let now = Timestamp::from_second(Timestamp::now().as_second()).unwrap_or(Timestamp::MAX);
    now.saturating_add(LEASE_TTL)
        .unwrap_or(Timestamp::MAX)
        .to_string()
}

fn create_lease(session: &mut Session<'_>, deadline: Deadline) -> Result<String, String> {
    let labels = BTreeMap::from([(LABEL_GC_EXPIRE.to_owned(), lease_expiry_rfc3339())]);
    let response: CreateLeaseResponse = session
        .unary(
            PATH_LEASES_CREATE,
            &CreateLeaseRequest {
                id: String::new(),
                labels,
            },
            deadline,
        )
        .map_err(|status| format_status("creating containerd lease", &status))?;
    let lease_id = response
        .lease
        .map(|lease| lease.id)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            "creating containerd lease failed: response contained no lease ID".to_owned()
        })?;
    if lease_id.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(format!(
            "creating containerd lease failed: lease ID `{}` is not valid ASCII gRPC metadata",
            lease_id.escape_debug()
        ));
    }
    Ok(lease_id)
}

fn delete_lease(
    session: &mut Session<'_>,
    lease_id: &str,
    deadline: Deadline,
) -> Result<(), GrpcError> {
    let result: Result<Empty, GrpcError> = session.unary(
        PATH_LEASES_DELETE,
        &DeleteLeaseRequest {
            id: lease_id.to_owned(),
            sync: false,
        },
        deadline,
    );
    match result {
        Ok(_) => Ok(()),
        Err(err) if err.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Releases `lease_id`, reconnecting once to retry if `session` hits a transport error.
/// Status errors are ignored because `containerd.io/gc.expire` bounds lease lifetime as a fallback.
fn release_lease<'a>(
    socket: &Path,
    namespace: &'a str,
    mut session: Session<'a>,
    lease_id: &str,
    deadline: Deadline,
) -> Result<Session<'a>, GrpcError> {
    if !matches!(
        delete_lease(&mut session, lease_id, deadline),
        Err(GrpcError::Transport(_))
    ) {
        return Ok(session);
    }
    drop(session);
    let mut fresh = Session::connect(socket, namespace, deadline)?;
    if let Err(err @ GrpcError::Transport(_)) = delete_lease(&mut fresh, lease_id, deadline) {
        return Err(err);
    }
    Ok(fresh)
}

fn prepare_snapshot(
    session: &mut Session<'_>,
    key: &str,
    parent_chain_id: &str,
    deadline: Deadline,
) -> Result<Vec<proto::Mount>, String> {
    let response: PrepareSnapshotResponse = session
        .unary(
            PATH_SNAPSHOTS_PREPARE,
            &PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.to_owned(),
                parent: parent_chain_id.to_owned(),
                labels: BTreeMap::new(),
            },
            deadline,
        )
        .map_err(|status| format_status(&format!("preparing snapshot `{key}`"), &status))?;
    Ok(response.mounts)
}

fn remove_snapshot(
    session: &mut Session<'_>,
    snapshotter: &str,
    key: &str,
    deadline: Deadline,
) -> Result<(), String> {
    let result: Result<Empty, _> = session.unary(
        PATH_SNAPSHOTS_REMOVE,
        &SnapshotKey {
            snapshotter: snapshotter.to_owned(),
            key: key.to_owned(),
        },
        deadline,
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

pub fn create_and_start(socket: &Path, namespace: &str, config: &RunConfig) -> Result<(), String> {
    if config.id.is_empty() {
        return Err("the container ID is empty: name a unique container ID".to_owned());
    }
    let log_uri = file_stdio_uri(&config.log_path);
    let mut spec_input = config.spec.clone();
    if spec_input.cgroups_path.is_none() {
        spec_input.cgroups_path = Some(format!("/{namespace}/{}", config.id));
    }
    let spec_json = build_oci_spec_json(&spec_input)?;

    let deadline = config.deadline;
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("creating container `{}`", config.id), &status))?;

    // Hold a GC lease across `Snapshots/Prepare` and `Containers/Create`, matching containerd's
    // `Client.NewContainer`, so GC cannot reap the new active snapshot before the container record
    // pins `snapshot_key`:
    // https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/client/client.go#L340-L377
    let lease_id = create_lease(&mut session, deadline)?;
    let created = session.with_lease(&lease_id, |session| {
        let mounts = prepare_snapshot(session, &config.id, &config.parent_chain_id, deadline)?;
        create_container(session, config, spec_json, deadline)?;
        Ok(mounts)
    });
    let mounts = match created {
        Ok(mounts) => {
            // The container record now pins `snapshot_key` in boltdb; release the lease now,
            // reconnecting on a transport error so a broken stream does not poison `create_task`.
            session = match release_lease(socket, namespace, session, &lease_id, deadline) {
                Ok(session) => session,
                Err(status) => {
                    let releasing =
                        format!("releasing lease `{lease_id}` of container `{}`", config.id);
                    let error = format_status(&releasing, &status);
                    return Err(rollback(socket, namespace, &config.id, error));
                }
            };
            mounts
        }
        Err(error) => {
            let _ = release_lease(
                socket,
                namespace,
                session,
                &lease_id,
                Deadline::after(LEASE_DELETE_TIMEOUT),
            );
            // An unacknowledged create may have collided with another container's ID.
            // Releasing the lease lets containerd collect an unreferenced snapshot.
            return Err(error);
        }
    };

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
    deadline: Deadline,
) -> Result<(), String> {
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
            deadline,
        )
        .map_err(|status| format_status(&format!("creating container `{}`", config.id), &status))?;
    Ok(())
}

fn create_task(
    session: &mut Session<'_>,
    id: &str,
    rootfs: Vec<proto::Mount>,
    log_uri: &str,
    deadline: Deadline,
) -> Result<(), String> {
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
            deadline,
        )
        .map_err(|status| format_status(&format!("creating task `{id}`"), &status))?;
    Ok(())
}

fn start_task(session: &mut Session<'_>, id: &str, deadline: Deadline) -> Result<(), String> {
    let _: StartResponse = session
        .unary(
            PATH_TASKS_START,
            &StartRequest {
                container_id: id.to_owned(),
                exec_id: String::new(),
            },
            deadline,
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
/// Percent-encodes every byte outside `/` and
/// [RFC 3986](https://www.rfc-editor.org/rfc/rfc3986.html#section-2.3) unreserved characters so
/// `url.Parse` in `containerd-shim-runc-v2` recovers the exact filesystem path:
/// <https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/cmd/containerd-shim-runc-v2/process/io.go#L110-L122>.
fn file_stdio_uri(path: &AbsolutePath) -> String {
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

pub fn remove_checked(
    socket: &Path,
    namespace: &str,
    id: &str,
    log_if_owned: impl FnOnce(&BTreeMap<String, String>) -> Result<Option<PathBuf>, String>,
) -> Result<(), String> {
    use crate::proto::{GetContainerRequest, GetContainerResponse};
    let by = Deadline::after(REMOVE_TIMEOUT);
    let op = format!("inspecting container `{id}`");
    let mut session =
        Session::connect(socket, namespace, by).map_err(|why| format_status(&op, &why))?;
    let got: Result<GetContainerResponse, _> = session.unary(
        "/containerd.services.containers.v1.Containers/Get",
        &GetContainerRequest { id: id.to_owned() },
        by,
    );
    let entry = match got {
        Ok(found) => found
            .container
            .filter(|entry| entry.id == id)
            .ok_or_else(|| format!("containerd answered without the requested container `{id}`"))?,
        Err(why) if why.code() == Some(GrpcCode::NotFound) => {
            // Older clients removed metadata before the ID-named rootfs. Without its
            // ownership labels, a surviving snapshot cannot be deleted safely.
            let key = SnapshotKey {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: id.to_owned(),
            };
            let stat: Result<Empty, _> = session.unary(PATH_SNAPSHOTS_STAT, &key, by);
            return match stat {
                Err(why) if why.code() == Some(GrpcCode::NotFound) => Ok(()),
                Err(why) => Err(format_status(
                    &format!("checking for snapshot `{id}`"),
                    &why,
                )),
                Ok(_) => Err(format!(
                    "snapshot `{id}` remains without container metadata identifying its owner"
                )),
            };
        }
        Err(why) => return Err(format_status(&op, &why)),
    };
    let log = log_if_owned(&entry.labels)?;
    remove_on(
        &mut session,
        id,
        &entry.snapshotter,
        &entry.snapshot_key,
        log.as_deref(),
        by,
    )
}

pub fn list_containers(
    socket: &Path,
    namespace: &str,
    filter: &str,
) -> Result<Vec<ContainerSummary>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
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
            deadline,
        )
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

pub fn task_status(socket: &Path, namespace: &str, id: &str) -> Result<Option<TaskStatus>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("inspecting task `{id}`"), &status))?;
    task_status_on(&mut session, id, deadline)
}

fn task_status_on(
    session: &mut Session<'_>,
    id: &str,
    deadline: Deadline,
) -> Result<Option<TaskStatus>, String> {
    let response: GetTaskResponse = match session.unary(
        PATH_TASKS_GET,
        &GetTaskRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
        deadline,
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

pub fn wait_task(
    socket: &Path,
    namespace: &str,
    id: &str,
    timeout: Duration,
) -> Result<u32, String> {
    let deadline = Deadline::after(timeout);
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

pub fn kill_and_remove(socket: &Path, namespace: &str, id: &str) -> Result<(), String> {
    let deadline = Deadline::after(REMOVE_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("inspecting task `{id}`"), &status))?;
    remove_on(&mut session, id, SNAPSHOTTER, id, None, deadline)
}

fn remove_on(
    session: &mut Session<'_>,
    id: &str,
    snapshotter: &str,
    key: &str,
    log: Option<&Path>,
    deadline: Deadline,
) -> Result<(), String> {
    if let Some(status) = task_status_on(session, id, deadline)? {
        if matches!(
            status.state,
            TaskState::Running | TaskState::Paused | TaskState::Pausing
        ) {
            kill_task(session, id, deadline)?;
            wait_killed_task(
                session,
                id,
                deadline.earlier(Deadline::after(KILL_WAIT_TIMEOUT)),
            )?;
        }
        delete_task(session, id, deadline)?;
    }
    // Keep the ownership labels until every part can be confirmed gone on a retry.
    if !key.is_empty() {
        remove_snapshot(session, snapshotter, key, deadline)?;
    }
    if let Some(log) = log {
        match fs::remove_file(log) {
            Err(why) if why.kind() == io::ErrorKind::NotFound => {}
            result => result.context(format_args!("removing {} failed", log.display()))?,
        }
    }
    delete_container(session, id, deadline)
}

fn kill_task(session: &mut Session<'_>, id: &str, deadline: Deadline) -> Result<(), String> {
    let result: Result<Empty, _> = session.unary(
        PATH_TASKS_KILL,
        &KillRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
            signal: Signal::KILL.as_raw().cast_unsigned(),
            all: true,
        },
        deadline,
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

fn wait_killed_task(session: &mut Session<'_>, id: &str, deadline: Deadline) -> Result<(), String> {
    let result: Result<WaitResponse, _> = session.unary(
        PATH_TASKS_WAIT,
        &WaitRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
        deadline,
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

fn delete_task(session: &mut Session<'_>, id: &str, deadline: Deadline) -> Result<(), String> {
    let result: Result<DeleteTaskResponse, _> = session.unary(
        PATH_TASKS_DELETE,
        &DeleteTaskRequest {
            container_id: id.to_owned(),
        },
        deadline,
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(&format!("deleting task `{id}`"), &status)),
    }
}

fn delete_container(session: &mut Session<'_>, id: &str, deadline: Deadline) -> Result<(), String> {
    let result: Result<Empty, _> = session.unary(
        PATH_CONTAINERS_DELETE,
        &DeleteContainerRequest { id: id.to_owned() },
        deadline,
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

#[cfg(test)]
mod tests {
    use schema::ir::AbsolutePath;

    use super::file_stdio_uri;

    fn percent_decode(input: &str) -> Result<String, String> {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let (Some(&b1), Some(&b2)) = (bytes.get(i + 1), bytes.get(i + 2)) else {
                    return Err(format!("truncated percent escape in {input}"));
                };
                let hi = char::from(b1)
                    .to_digit(16)
                    .ok_or_else(|| format!("invalid hex digit {b1} in {input}"))?;
                let lo = char::from(b2)
                    .to_digit(16)
                    .ok_or_else(|| format!("invalid hex digit {b2} in {input}"))?;
                let decoded = u8::try_from((hi << 4) | lo).map_err(|err| err.to_string())?;
                out.push(decoded);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).map_err(|err| err.to_string())
    }

    #[test]
    fn file_stdio_uri_encodes_uri_unsafe_path_bytes() {
        let plain = AbsolutePath::from_static("/run/pumpkin/logs/run-1.box_0~a.log");
        assert_eq!(file_stdio_uri(&plain), format!("file://{plain}"));

        let tricky = "/tmp/dir #1/query?a=1&b=2/100% done/caf\u{00e9}\tline.log";
        let uri = file_stdio_uri(&AbsolutePath::try_from(tricky.to_owned()).unwrap());
        let encoded_path = uri.strip_prefix("file://").unwrap();
        assert!(!encoded_path.contains('#'), "unescaped `#` in {uri}");
        assert!(!encoded_path.contains('?'), "unescaped `?` in {uri}");
        assert!(!encoded_path.contains(' '), "unescaped space in {uri}");
        assert!(!encoded_path.contains('\t'), "unescaped tab in {uri}");
        assert!(encoded_path.is_ascii(), "non-ASCII byte in {uri}");
        assert_eq!(
            uri,
            "file:///tmp/dir%20%231/query%3Fa%3D1%26b%3D2/100%25%20done/caf%C3%A9%09line.log"
        );
        assert_eq!(percent_decode(encoded_path).unwrap(), tricky);
    }
}
