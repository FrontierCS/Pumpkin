use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use jiff::Timestamp;
use stdx::{Context as _, Deadline};

use super::{
    ContainerSummary, KILL_WAIT_TIMEOUT, Labels, PATH_TASKS_WAIT, REMOVE_TIMEOUT, RunConfig,
    TaskState, container_call, container_created, containers_call, delete_lease_call, drive,
    file_stdio_uri, lease_call, lease_created, lease_deleted, list_owned_on, listed, prepare_call,
    remove, remove_checked_on, snapshot_prepared, spec, start_call, task_call, task_created,
    task_started,
};
use crate::proto::WaitResponse;
use crate::rpc;
use crate::transport::{CALL_TIMEOUT, GrpcError, Session, format_status};

const LEASE_DELETE_TIMEOUT: Duration = Duration::from_secs(30);

fn delete_lease(
    session: &mut Session<'_, UnixStream>,
    lease_id: &str,
    deadline: Deadline,
) -> Result<(), GrpcError> {
    lease_deleted(session.send(delete_lease_call(lease_id), deadline))
}

/// Releases `lease_id`, reconnecting once to retry if `session` hits a transport error.
/// Status errors are ignored because `containerd.io/gc.expire` bounds lease lifetime as a fallback.
fn release_lease<'a>(
    socket: &Path,
    namespace: &'a str,
    mut session: Session<'a, UnixStream>,
    lease_id: &str,
    deadline: Deadline,
) -> Result<Session<'a, UnixStream>, GrpcError> {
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

pub(crate) fn create_and_start(
    socket: &Path,
    namespace: &str,
    config: &RunConfig,
) -> Result<(), String> {
    let log_uri = file_stdio_uri(&config.log_path);
    let spec_json = spec(namespace, config, &config.labels)?;
    let id = &config.id;

    let deadline = Deadline::after(config.timeout);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("creating container `{id}`"), &status))?;

    // Hold a GC lease across `Snapshots/Prepare` and `Containers/Create`, matching containerd's
    // `Client.NewContainer`, so GC cannot reap the new active snapshot before the container record
    // pins `snapshot_key`:
    // https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/client/client.go#L340-L377
    let unowned = Labels::new();
    let lease = lease_call("", &unowned, Timestamp::now());
    let lease_id = lease_created(session.send(lease, deadline), "", &unowned)?;
    let prepare = prepare_call(id, config.parent_chain_id.clone(), unowned).leased(&lease_id);
    let created = snapshot_prepared(session.send(prepare, deadline), id).and_then(|mounts| {
        let call = container_call(config, spec_json, config.labels.clone()).leased(&lease_id);
        container_created(session.send(call, deadline), id)?;
        Ok(mounts)
    });
    let mounts = match created {
        Ok(mounts) => {
            // The container record now pins the snapshot. Reconnect on a transport
            // error so a broken stream does not poison the task request.
            session = match release_lease(socket, namespace, session, &lease_id, deadline) {
                Ok(session) => session,
                Err(status) => {
                    let error = format_status(&format!("creating task `{id}`"), &status);
                    return Err(rollback(socket, namespace, id, error));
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

    let task = task_call(id, mounts, log_uri);
    let started = task_created(session.send(task, deadline), id)
        .map_err(|why| format_status(&format!("creating task `{id}`"), &why))
        .and_then(|()| task_started(session.send(start_call(id), deadline), id));
    drop(session);
    started.map_err(|error| rollback(socket, namespace, id, error))
}

fn rollback(socket: &Path, namespace: &str, id: &str, message: String) -> String {
    match kill_and_remove(socket, namespace, id) {
        Ok(()) => message,
        Err(err) => format!("{message}; cleanup failed: {err}"),
    }
}

pub(crate) fn remove_checked(
    socket: &Path,
    namespace: &str,
    id: &str,
    log_if_owned: impl Fn(&Labels) -> Result<Option<PathBuf>, String>,
) -> Result<(), String> {
    let by = Deadline::after(REMOVE_TIMEOUT);
    let mut session = Session::connect(socket, namespace, by)
        .map_err(|why| format_status(&format!("inspecting container `{id}`"), &why))?;
    remove_checked_on(&mut session, id, log_if_owned, unlink, by, || {
        by.earlier(Deadline::after(KILL_WAIT_TIMEOUT))
    })
}

fn unlink(log: &Path) -> Result<(), String> {
    match fs::remove_file(log) {
        Err(why) if why.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result.context(log.display()),
    }
}

pub(crate) fn list_owned(
    socket: &Path,
    namespace: &str,
    filter: &str,
) -> Result<Vec<String>, String> {
    let by = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, by)
        .map_err(|why| format_status("listing container resources", &why))?;
    list_owned_on(&mut session, filter, by)
}

pub(crate) fn list_containers(
    socket: &Path,
    namespace: &str,
    filter: &str,
) -> Result<Vec<ContainerSummary>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status("listing containers", &status))?;
    listed(session.send(containers_call(filter), deadline))
}

pub(crate) fn task_status(
    socket: &Path,
    namespace: &str,
    id: &str,
) -> Result<Option<TaskState>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("inspecting task `{id}`"), &status))?;
    remove::task(session.send(remove::get_task(id), deadline), id)
}

pub(crate) fn wait_task(
    socket: &Path,
    namespace: &str,
    id: &str,
    timeout: Duration,
) -> Result<u32, String> {
    let deadline = Deadline::after(timeout);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("waiting on task `{id}`"), &status))?;
    let reply = session.send(remove::wait_task(id), deadline);
    let response: WaitResponse = rpc::decode(reply, PATH_TASKS_WAIT)
        .map_err(|status| format_status(&format!("waiting on task `{id}`"), &status))?;
    Ok(response.exit_status)
}

pub(crate) fn kill_and_remove(socket: &Path, namespace: &str, id: &str) -> Result<(), String> {
    let by = Deadline::after(REMOVE_TIMEOUT);
    let mut session = Session::connect(socket, namespace, by)
        .map_err(|status| format_status(&format!("inspecting task `{id}`"), &status))?;
    let task = remove::task(session.send(remove::get_task(id), by), id)?;
    drive(
        &mut session,
        remove::Remove::rollback(id, task),
        |_| Ok(None),
        unlink,
        by,
        || by.earlier(Deadline::after(KILL_WAIT_TIMEOUT)),
    )
}
