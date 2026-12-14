//! Remove the task, storage and log before deleting the container metadata
//! that a retry needs to identify them.

use std::mem;
use std::path::{Path, PathBuf};

use prost::Message;

use super::ownership::{belongs, container, get_container, get_lease, lease};
use super::{
    CONTAINER_LABEL, Labels, PATH_CONTAINERS_DELETE, PATH_SNAPSHOTS_REMOVE, PATH_SNAPSHOTS_STAT,
    PATH_TASKS_DELETE, PATH_TASKS_GET, PATH_TASKS_KILL, PATH_TASKS_WAIT, PENDING_LABEL, TaskState,
    clear_pending_call, delete_lease_call, lease_deleted, pending_cleared,
};
use crate::SNAPSHOTTER;
use crate::proto::{
    DeleteContainerRequest, DeleteTaskRequest, DeleteTaskResponse, Empty, GetTaskRequest,
    GetTaskResponse, KillRequest, SNAPSHOT_ACTIVE, SnapshotKey, StatSnapshotResponse, WaitRequest,
    WaitResponse,
};
use crate::rpc::{Call, Reply, decode};
use crate::transport::{GrpcCode, format_status};

pub(crate) struct Remove {
    id: String,
    phase: Phase,
}

pub(crate) enum Step<'a> {
    Send(Call),
    WaitKilled(Call),
    Check(&'a Labels),
    Unlink(&'a Path),
    Done(Result<(), String>),
}

enum Phase {
    Inspect,
    Check(Labels, Resource),
    Task(TaskOp, Storage),
    Storage(StorageOp, Finish),
    VerifyContainer,
    Unlink(PathBuf),
    DeleteContainer,
    Done(Result<(), String>),
}

enum Resource {
    Container(SnapshotKey),
    Lease(Finish),
    Snapshot(Finish),
}

enum TaskOp {
    Inspect(Option<String>),
    ClearPending(TaskState),
    Kill,
    Wait,
    Delete,
    Verify(String),
}

enum Storage {
    Tracked(Option<PathBuf>),
    Untracked(Option<SnapshotKey>, Option<PathBuf>),
}

enum StorageOp {
    CheckLease,
    DeleteLease,
    CheckSnapshot,
    Remove(SnapshotKey),
    Verify(SnapshotKey, String),
}

enum Finish {
    Absent,
    Present(Option<PathBuf>),
}

impl Remove {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            phase: Phase::Inspect,
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(super) fn rollback(id: &str, task: Option<TaskState>) -> Self {
        let storage = Storage::Untracked(Some(rootfs(id)), None);
        Self {
            id: id.to_owned(),
            phase: match task {
                Some(state) => storage.stop(state),
                None => storage.remove(),
            },
        }
    }

    pub(crate) fn step(&self) -> Step<'_> {
        let id = &self.id;
        let call = match &self.phase {
            Phase::Inspect | Phase::VerifyContainer => get_container(id),
            Phase::Check(labels, _) => return Step::Check(labels),
            Phase::Task(operation, _) => return operation.step(id),
            Phase::Storage(operation, _) => operation.call(id),
            Phase::Unlink(path) => return Step::Unlink(path),
            Phase::DeleteContainer => Call::new(
                PATH_CONTAINERS_DELETE,
                &DeleteContainerRequest { id: id.clone() },
            ),
            Phase::Done(result) => return Step::Done(result.clone()),
        };
        Step::Send(call)
    }

    pub(crate) fn replied(&mut self, reply: Reply) {
        self.transition(|phase, id| phase.replied(id, reply));
    }

    pub(crate) fn checked(&mut self, result: Result<Option<PathBuf>, String>) {
        self.transition(|phase, id| {
            let Phase::Check(mut labels, resource) = phase else {
                unreachable!("ownership is checked only for inspected metadata")
            };
            let log = result?;
            Ok(match resource {
                Resource::Container(key) => {
                    let storage = if labels.contains_key(CONTAINER_LABEL) {
                        if !belongs(&labels, id) || key.snapshotter != SNAPSHOTTER || key.key != id
                        {
                            return Err(format!(
                                "container `{id}` identifies a different snapshot or owner"
                            ));
                        }
                        Storage::Tracked(log)
                    } else {
                        // An older container's own snapshot key is the only
                        // authority for removing an unlabelled rootfs.
                        Storage::Untracked((!key.key.is_empty()).then_some(key), log)
                    };
                    Phase::Task(TaskOp::Inspect(labels.remove(PENDING_LABEL)), storage)
                }
                // Revoke the lease before looking for a late snapshot. Prepare
                // checks the lease in the transaction that publishes its key.
                Resource::Lease(finish) => Phase::Storage(StorageOp::DeleteLease, finish),
                Resource::Snapshot(finish) => Phase::Storage(StorageOp::Remove(rootfs(id)), finish),
            })
        });
    }

    pub(crate) fn unlinked(&mut self, result: Result<(), String>) {
        assert!(matches!(self.phase, Phase::Unlink(_)));
        self.phase = result.map_or_else(|why| Phase::Done(Err(why)), |()| Phase::DeleteContainer);
    }

    fn transition(&mut self, next: impl FnOnce(Phase, &str) -> Result<Phase, String>) {
        let phase = mem::replace(&mut self.phase, Phase::Done(Ok(())));
        self.phase = next(phase, &self.id).unwrap_or_else(|why| Phase::Done(Err(why)));
    }
}

impl Phase {
    fn replied(self, id: &str, reply: Reply) -> Result<Self, String> {
        Ok(match self {
            Self::Inspect => match container(reply, id)? {
                Some(entry) => Self::Check(
                    entry.labels,
                    Resource::Container(SnapshotKey {
                        snapshotter: entry.snapshotter,
                        key: entry.snapshot_key,
                    }),
                ),
                None => Self::Storage(StorageOp::CheckLease, Finish::Absent),
            },
            Self::Task(operation, storage) => return operation.replied(id, reply, storage),
            Self::Storage(operation, finish) => return operation.replied(id, reply, finish),
            Self::VerifyContainer => {
                // Metadata can appear even after lease revocation.
                if container(reply, id)?.is_some() {
                    return Err(format!(
                        "container `{id}` appeared during cleanup; retry the sweep"
                    ));
                }
                Self::Done(Ok(()))
            }
            Self::DeleteContainer => {
                found::<Empty>(
                    reply,
                    PATH_CONTAINERS_DELETE,
                    &format!("deleting container `{id}`"),
                )?;
                Self::Done(Ok(()))
            }
            Self::Check(..) | Self::Unlink(_) | Self::Done(_) => {
                unreachable!("only RPC steps take replies")
            }
        })
    }
}

impl TaskOp {
    fn step(&self, id: &str) -> Step<'static> {
        Step::Send(match self {
            Self::Inspect(_) | Self::Verify(_) => get_task(id),
            Self::ClearPending(_) => clear_pending_call(id),
            Self::Kill => Call::new(
                PATH_TASKS_KILL,
                &KillRequest {
                    container_id: id.to_owned(),
                    exec_id: String::new(),
                    // SIGKILL in the daemon's Linux ABI, independent of the client's OS.
                    signal: 9,
                    all: true,
                },
            ),
            Self::Wait => return Step::WaitKilled(wait_task(id)),
            Self::Delete => Call::new(
                PATH_TASKS_DELETE,
                &DeleteTaskRequest {
                    container_id: id.to_owned(),
                },
            ),
        })
    }

    fn replied(self, id: &str, reply: Reply, storage: Storage) -> Result<Phase, String> {
        Ok(match self {
            Self::Inspect(pending) => {
                let task = task(reply, id)?;
                if let Some(pending) = pending {
                    let Some(state) = task.filter(|s| pending == id && *s != TaskState::Unknown)
                    else {
                        return Err(format!(
                            "task `{id}` may still be starting, so its container and snapshot were left for a later reap"
                        ));
                    };
                    // Record evidence that Tasks/Create took effect before a
                    // possibly unacknowledged delete can destroy that evidence.
                    Phase::Task(Self::ClearPending(state), storage)
                } else if let Some(state) = task {
                    storage.stop(state)
                } else {
                    // A failed shim shutdown may require another Tasks/Delete
                    // even when Tasks/Get no longer sees a process.
                    Phase::Task(Self::Delete, storage)
                }
            }
            Self::ClearPending(state) => {
                pending_cleared(reply, id)?;
                storage.stop(state)
            }
            Self::Kill => {
                if let Err(status) = decode::<Empty>(reply, PATH_TASKS_KILL)
                    && !matches!(
                        status.code(),
                        Some(GrpcCode::NotFound | GrpcCode::FailedPrecondition)
                    )
                {
                    return Err(format_status(&format!("killing task `{id}`"), &status));
                }
                Phase::Task(Self::Wait, storage)
            }
            Self::Wait => {
                found::<WaitResponse>(
                    reply,
                    PATH_TASKS_WAIT,
                    &format!("waiting for killed task `{id}`"),
                )?;
                Phase::Task(Self::Delete, storage)
            }
            Self::Delete => match deleted::<DeleteTaskResponse>(
                reply,
                PATH_TASKS_DELETE,
                &format!("deleting task `{id}`"),
            )? {
                None => storage.remove(),
                Some(why) => Phase::Task(Self::Verify(why), storage),
            },
            Self::Verify(why) => {
                if task(reply, id)?.is_some() {
                    return Err(why);
                }
                storage.remove()
            }
        })
    }
}

impl Storage {
    fn stop(self, state: TaskState) -> Phase {
        let operation = match state {
            TaskState::Running | TaskState::Paused | TaskState::Pausing => TaskOp::Kill,
            TaskState::Unknown | TaskState::Created | TaskState::Stopped => TaskOp::Delete,
        };
        Phase::Task(operation, self)
    }

    fn remove(self) -> Phase {
        match self {
            Self::Tracked(log) => Phase::Storage(StorageOp::CheckLease, Finish::Present(log)),
            Self::Untracked(None, log) => Finish::Present(log).next(),
            Self::Untracked(Some(key), log) => {
                Phase::Storage(StorageOp::Remove(key), Finish::Present(log))
            }
        }
    }
}

impl StorageOp {
    fn call(&self, id: &str) -> Call {
        match self {
            Self::CheckLease => get_lease(id),
            Self::DeleteLease => delete_lease_call(id),
            Self::CheckSnapshot => Call::new(PATH_SNAPSHOTS_STAT, &rootfs(id)),
            Self::Remove(key) => Call::new(PATH_SNAPSHOTS_REMOVE, key),
            Self::Verify(key, _) => Call::new(PATH_SNAPSHOTS_STAT, key),
        }
    }

    fn replied(self, id: &str, reply: Reply, finish: Finish) -> Result<Phase, String> {
        Ok(match self {
            Self::CheckLease => match lease(reply, id)? {
                None => Phase::Storage(Self::CheckSnapshot, finish),
                Some(labels) if belongs(&labels, id) => {
                    Phase::Check(labels, Resource::Lease(finish))
                }
                Some(_) => return Err(format!("lease `{id}` lacks matching ownership labels")),
            },
            Self::DeleteLease => {
                lease_deleted(reply)
                    .map_err(|why| format_status(&format!("releasing lease `{id}`"), &why))?;
                Phase::Storage(Self::CheckSnapshot, finish)
            }
            Self::CheckSnapshot => {
                let Some(stat) = snapshot(reply, id)? else {
                    return Ok(finish.next());
                };
                // Prepare may add an existing snapshot to a lease. Membership
                // alone gives no authority to remove it.
                let info = stat
                    .info
                    .filter(|s| s.name == id && s.kind == SNAPSHOT_ACTIVE && belongs(&s.labels, id))
                    .ok_or_else(|| {
                        format!("snapshot `{id}` remains without container metadata identifying its owner")
                    })?;
                Phase::Check(info.labels, Resource::Snapshot(finish))
            }
            Self::Remove(key) => match deleted::<Empty>(
                reply,
                PATH_SNAPSHOTS_REMOVE,
                &format!("removing snapshot `{}`", key.key),
            )? {
                None => finish.next(),
                // Remove also returns NotFound if the snapshot's parent is missing.
                Some(why) => Phase::Storage(Self::Verify(key, why), finish),
            },
            Self::Verify(key, why) => {
                if snapshot(reply, &key.key)?.is_some() {
                    return Err(why);
                }
                finish.next()
            }
        })
    }
}

impl Finish {
    fn next(self) -> Phase {
        match self {
            Self::Absent => Phase::VerifyContainer,
            Self::Present(Some(log)) => Phase::Unlink(log),
            Self::Present(None) => Phase::DeleteContainer,
        }
    }
}

fn rootfs(id: &str) -> SnapshotKey {
    SnapshotKey {
        snapshotter: SNAPSHOTTER.to_owned(),
        key: id.to_owned(),
    }
}

pub(crate) fn get_task(id: &str) -> Call {
    Call::new(
        PATH_TASKS_GET,
        &GetTaskRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
    )
}

pub(crate) fn task(reply: Reply, id: &str) -> Result<Option<TaskState>, String> {
    let Some(response) =
        found::<GetTaskResponse>(reply, PATH_TASKS_GET, &format!("inspecting task `{id}`"))?
    else {
        return Ok(None);
    };
    let process = response
        .process
        .filter(|p| p.id == id && (p.container_id.is_empty() || p.container_id == id))
        .ok_or_else(|| format!("containerd answered without the requested task `{id}`"))?;
    Ok(Some(TaskState::from_proto(process.status)))
}

pub(super) fn wait_task(id: &str) -> Call {
    Call::new(
        PATH_TASKS_WAIT,
        &WaitRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        },
    )
}

fn snapshot(reply: Reply, key: &str) -> Result<Option<StatSnapshotResponse>, String> {
    found(
        reply,
        PATH_SNAPSHOTS_STAT,
        &format!("checking for snapshot `{key}`"),
    )
}

fn found<T: Message + Default>(
    reply: Reply,
    path: &'static str,
    action: &str,
) -> Result<Option<T>, String> {
    match decode(reply, path) {
        Ok(response) => Ok(Some(response)),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(None),
        Err(status) => Err(format_status(action, &status)),
    }
}

// Both a task and a snapshot can survive a delete that returned NotFound.
fn deleted<T: Message + Default>(
    reply: Reply,
    path: &'static str,
    action: &str,
) -> Result<Option<String>, String> {
    match decode::<T>(reply, path) {
        Ok(_) => Ok(None),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => {
            Ok(Some(format_status(action, &status)))
        }
        Err(status) => Err(format_status(action, &status)),
    }
}
