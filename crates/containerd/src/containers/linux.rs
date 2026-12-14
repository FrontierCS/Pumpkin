use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use jiff::Timestamp;
use stdx::{Context as _, Deadline};

use super::create::{Create, Recovery, Step};
use super::{
    ContainerSummary, KILL_WAIT_TIMEOUT, Labels, PATH_TASKS_WAIT, REMOVE_TIMEOUT, RunConfig,
    TaskState, containers_call, delete_lease_call, drive, lease_deleted, list_owned_on, listed,
    remove, remove_checked_on,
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
    let mut create = Create::new(namespace, config, None, Timestamp::now())?;
    let id = &config.id;
    let by = Deadline::after(config.timeout);
    let mut session = Session::connect(socket, namespace, by)
        .map_err(|why| format_status(&format!("creating container `{id}`"), &why))?;
    loop {
        match create.step() {
            Step::Send(call) => create.replied(session.send(call, by)),
            Step::Release(lease) => {
                session =
                    release_lease(socket, namespace, session, &lease, by).map_err(|error| {
                        let message = format_status(&format!("creating task `{id}`"), &error);
                        rollback(socket, namespace, id, message)
                    })?;
                create.released();
            }
            Step::Checkpoint(_) => unreachable!("a temporary lease has no journal"),
            Step::Done(Ok(())) => return Ok(()),
            Step::Done(Err(why)) => {
                match create.recovery {
                    Recovery::Lease(lease) => {
                        let by = Deadline::after(LEASE_DELETE_TIMEOUT);
                        let _ = release_lease(socket, namespace, session, &lease, by);
                    }
                    Recovery::Container => {
                        drop(session);
                        return Err(rollback(socket, namespace, id, why));
                    }
                    Recovery::Unclaimed => {}
                    Recovery::Journal => unreachable!("the instance uses an anonymous lease"),
                }
                return Err(why);
            }
        }
    }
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
