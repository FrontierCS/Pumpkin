//! Container lifecycle calls over a fragmented byte stream and a virtual clock.

use std::cell::{Ref, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use prost::Message;
use schema::ir::AbsolutePath;

use self::Rejected::{Conflict, Exists, Invalid, Missing};
use crate::containers::{self, KILL_WAIT_TIMEOUT, REMOVE_TIMEOUT};
use crate::transport::{CALL_TIMEOUT, MAX_DECODING_BYTES, Session, encode_grpc_message};
use crate::{Creation, DEFAULT_NAMESPACE, file_stdio_uri, proto as p};

mod wire;
pub use wire::{Readiness, Wire};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub enum Rpc {
    CreateLease,
    ListLeases,
    DeleteLease,
    Prepare,
    Stat,
    ListSnapshots,
    RemoveSnapshot,
    CreateContainer,
    GetContainer,
    UpdateContainer,
    ListContainers,
    DeleteContainer,
    CreateTask,
    StartTask,
    GetTask,
    KillTask,
    WaitTask,
    DeleteTask,
}

impl Rpc {
    fn lifecycle(self) -> bool {
        matches!(
            self,
            Self::CreateTask
                | Self::StartTask
                | Self::KillTask
                | Self::WaitTask
                | Self::DeleteTask
                | Self::RemoveSnapshot
                | Self::DeleteContainer
        )
    }

    fn resource(self, payload: &[u8]) -> Result<Option<String>, prost::DecodeError> {
        Ok(Some(match self {
            Self::ListLeases | Self::ListSnapshots | Self::ListContainers => return Ok(None),
            Self::CreateLease => p::CreateLeaseRequest::decode(payload)?.id,
            Self::DeleteLease => p::DeleteLeaseRequest::decode(payload)?.id,
            Self::Prepare => p::PrepareSnapshotRequest::decode(payload)?.key,
            Self::Stat | Self::RemoveSnapshot => p::SnapshotKey::decode(payload)?.key,
            Self::CreateContainer => {
                return Ok(p::CreateContainerRequest::decode(payload)?
                    .container
                    .map(|c| c.id));
            }
            Self::GetContainer => p::GetContainerRequest::decode(payload)?.id,
            Self::UpdateContainer => {
                return Ok(p::UpdateContainerRequest::decode(payload)?
                    .container
                    .map(|c| c.id));
            }
            Self::DeleteContainer => p::DeleteContainerRequest::decode(payload)?.id,
            Self::CreateTask => p::CreateTaskRequest::decode(payload)?.container_id,
            Self::StartTask => p::StartRequest::decode(payload)?.container_id,
            Self::GetTask => p::GetTaskRequest::decode(payload)?.container_id,
            Self::KillTask => p::KillRequest::decode(payload)?.container_id,
            Self::WaitTask => p::WaitRequest::decode(payload)?.container_id,
            Self::DeleteTask => p::DeleteTaskRequest::decode(payload)?.container_id,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Fault {
    Before(Rpc),
    After(Rpc),
    /// Complete Tasks/Create with an error after opening the shim log.
    RejectTask,
    /// Acknowledge Tasks/Start but stop the process before its first inspection.
    ExitAfterStart,
    /// Publish Containers/Create after the first lookup has returned no metadata.
    DelayedContainer,
    /// Lose a successful task creation reply and hide that task from the next
    /// `invisible` lookups. The inventory still contains the task.
    DelayedTask {
        invisible: NonZeroU32,
    },
}

struct PendingFault {
    fault: Fault,
    skip: usize,
}

#[derive(Default)]
pub struct Inventory {
    pub reached: BTreeMap<Rpc, u64>,
    /// Successful task and cleanup operations, even if their replies were lost.
    pub lifecycle: BTreeMap<String, Vec<(Duration, Rpc)>>,
    pub lost_replies: Vec<Rpc>,
    /// Resource named on the wire by the last injected fault. List requests name no single ID.
    pub faulted_id: Option<String>,
    /// Resources still present at the first lease request for each sandbox.
    pub live_at_lease: BTreeMap<String, usize>,
    pub published_late: Vec<String>,
    pub leases: BTreeMap<String, p::Lease>,
    pub snapshots: BTreeMap<String, p::SnapshotInfo>,
    pub containers: BTreeMap<String, p::Container>,
    pub tasks: BTreeMap<String, p::Process>,
    pub logs: BTreeSet<String>,
    pub pins: BTreeMap<String, BTreeSet<String>>,
    pending_fault: Option<PendingFault>,
    pending: BTreeMap<String, p::Container>,
    invisible: BTreeMap<String, NonZeroU32>,
}

pub struct Daemon {
    state: RefCell<Inventory>,
    pub clock: stdx::time::Virtual,
    chunk: NonZeroUsize,
}

impl Daemon {
    pub fn new(chunk: NonZeroUsize) -> Self {
        Self {
            state: RefCell::default(),
            clock: stdx::time::Virtual::default(),
            chunk,
        }
    }

    /// Let `skip` matching requests through before injecting the fault.
    pub fn arm(&self, fault: Fault, skip: usize) {
        self.state.borrow_mut().pending_fault = Some(PendingFault { fault, skip });
    }

    pub fn running(&self, id: &str) -> bool {
        self.state
            .borrow()
            .tasks
            .get(id)
            .is_some_and(|task| task.status == RUNNING)
    }

    pub fn inventory(&self) -> Ref<'_, Inventory> {
        self.state.borrow()
    }

    /// A fresh connection whose caller supplies readiness and elapsed time.
    pub fn wire(&self) -> Wire<'_> {
        Wire::new(self)
    }

    fn session(&self, by: Duration) -> Result<Session<'_, Wire<'_>>, String> {
        Session::open(Wire::new(self), DEFAULT_NAMESPACE, by, None).map_err(|e| e.to_string())
    }

    pub fn confirm(
        &self,
        id: &str,
        operation: Creation,
        owner_label: &str,
        owner: &str,
    ) -> Result<(), String> {
        let by = self.clock.now().saturating_add(CALL_TIMEOUT);
        containers::confirm_on(
            &mut self.session(by)?,
            id,
            operation,
            owner_label,
            owner,
            by,
        )
    }

    pub fn list(&self, filter: &str) -> Result<Vec<String>, String> {
        let by = self.clock.now().saturating_add(CALL_TIMEOUT);
        containers::list_owned_on(&mut self.session(by)?, filter, by)
    }

    /// Remove the shim log requested by a container removal.
    pub fn unlink(&self, path: &Path) -> Result<(), String> {
        self.state.borrow_mut().unlink(path)
    }

    pub fn remove(
        &self,
        id: &str,
        log_if_owned: impl Fn(&BTreeMap<String, String>) -> Result<Option<PathBuf>, String>,
    ) -> Result<(), String> {
        let by = self.clock.now().saturating_add(REMOVE_TIMEOUT);
        containers::remove_checked_on(
            &mut self.session(by)?,
            id,
            log_if_owned,
            |path| self.state.borrow_mut().unlink(path),
            by,
            || by.min(self.clock.now().saturating_add(KILL_WAIT_TIMEOUT)),
        )
    }
}

#[derive(Debug)]
enum Rejected {
    Unknown = 2,
    Invalid = 3,
    Missing = 5,
    Exists = 6,
    TooLarge = 8,
    Conflict = 9,
}

impl From<prost::DecodeError> for Rejected {
    fn from(_: prost::DecodeError) -> Self {
        Self::Invalid
    }
}

type Response = Result<Vec<u8>, Rejected>;

fn reply(message: &impl Message) -> Response {
    if message.encoded_len() > MAX_DECODING_BYTES {
        return Err(Rejected::TooLarge);
    }
    encode_grpc_message(message).map_err(|_| Rejected::Invalid)
}

const CREATED: i32 = 1;
const RUNNING: i32 = 2;
const STOPPED: i32 = 3;

fn selected<T: Clone>(
    entries: &BTreeMap<String, T>,
    filters: &[String],
    labels: impl Fn(&T) -> &BTreeMap<String, String>,
) -> Vec<T> {
    entries
        .iter()
        .filter(|(id, value)| {
            filters.is_empty()
                || filters.iter().any(|filter| {
                    filter.is_empty()
                        || filter == &format!("id=={id:?}")
                        || labels(value)
                            .iter()
                            .any(|(k, v)| filter == &format!("labels.{k:?}=={v}"))
                })
        })
        .map(|(_, value)| value.clone())
        .collect()
}

impl Inventory {
    pub fn pending_fault(&self) -> Option<Fault> {
        self.pending_fault.as_ref().map(|pending| pending.fault)
    }

    fn fault_for(&mut self, rpc: Rpc) -> Option<Fault> {
        let pending = self.pending_fault.as_mut()?;
        let target = match pending.fault {
            Fault::Before(target) | Fault::After(target) => target,
            Fault::DelayedContainer => Rpc::CreateContainer,
            Fault::RejectTask | Fault::DelayedTask { .. } => Rpc::CreateTask,
            Fault::ExitAfterStart => Rpc::StartTask,
        };
        if rpc != target {
            return None;
        }
        if pending.skip > 0 {
            pending.skip -= 1;
            return None;
        }
        Some(pending.fault)
    }

    fn record_fault(&mut self, id: Option<String>) {
        self.faulted_id = id;
        self.pending_fault = None;
    }

    fn unlink(&mut self, path: &Path) -> Result<(), String> {
        let path = AbsolutePath::try_from(path.to_str().ok_or("non-UTF-8 log path")?.to_owned())?;
        self.logs.remove(&file_stdio_uri(&path));
        Ok(())
    }

    // Collection runs between Prepare and Create regardless of whether a reply
    // reaches the client. Only a lease or an existing container can pin a key.
    fn collect(&mut self) {
        self.snapshots.retain(|key, _| {
            self.pins.values().any(|keys| keys.contains(key))
                || self.containers.values().any(|c| c.snapshot_key == *key)
        });
    }

    fn apply(
        &mut self,
        rpc: Rpc,
        payload: &[u8],
        lease: Option<&str>,
        fault: Option<Fault>,
    ) -> Response {
        match rpc {
            Rpc::CreateLease => self.create_lease(Message::decode(payload)?),
            Rpc::ListLeases => {
                let r = p::ListLeasesRequest::decode(payload)?;
                let leases = selected(&self.leases, &r.filters, |l| &l.labels);
                reply(&p::ListLeasesResponse { leases })
            }
            Rpc::DeleteLease => {
                let id = p::DeleteLeaseRequest::decode(payload)?.id;
                self.leases.remove(&id).ok_or(Missing)?;
                self.pins.remove(&id);
                reply(&p::Empty {})
            }
            Rpc::Prepare => self.prepare(Message::decode(payload)?, lease),
            Rpc::Stat => {
                let r = p::SnapshotKey::decode(payload)?;
                let info = self.snapshots.get(&r.key).ok_or(Missing)?.clone();
                reply(&p::StatSnapshotResponse { info: Some(info) })
            }
            Rpc::ListSnapshots => {
                let r = p::ListSnapshotsRequest::decode(payload)?;
                let info = selected(&self.snapshots, &r.filters, |s| &s.labels);
                reply(&p::ListSnapshotsResponse { info })
            }
            Rpc::RemoveSnapshot => {
                let key = p::SnapshotKey::decode(payload)?.key;
                self.snapshots.remove(&key).ok_or(Missing)?;
                for keys in self.pins.values_mut() {
                    keys.remove(&key);
                }
                reply(&p::Empty {})
            }
            Rpc::CreateContainer => self.create_container(Message::decode(payload)?, fault),
            Rpc::GetContainer => self.get_container(p::GetContainerRequest::decode(payload)?.id),
            Rpc::UpdateContainer => self.update_container(Message::decode(payload)?),
            Rpc::ListContainers => {
                let r = p::ListContainersRequest::decode(payload)?;
                let containers = selected(&self.containers, &r.filters, |c| &c.labels);
                reply(&p::ListContainersResponse { containers })
            }
            Rpc::DeleteContainer => {
                let id = p::DeleteContainerRequest::decode(payload)?.id;
                self.containers.remove(&id).ok_or(Missing)?;
                reply(&p::Empty {})
            }
            Rpc::CreateTask => self.create_task(Message::decode(payload)?, fault),
            Rpc::StartTask => {
                self.start_task(&p::StartRequest::decode(payload)?.container_id, fault)
            }
            Rpc::GetTask => self.get_task(p::GetTaskRequest::decode(payload)?.container_id),
            Rpc::KillTask => {
                let id = p::KillRequest::decode(payload)?.container_id;
                let task = self.tasks.get_mut(&id).ok_or(Missing)?;
                task.status = STOPPED;
                task.exit_status = 137;
                reply(&p::Empty {})
            }
            Rpc::WaitTask => self.wait_task(&p::WaitRequest::decode(payload)?.container_id),
            Rpc::DeleteTask => {
                self.delete_task(p::DeleteTaskRequest::decode(payload)?.container_id)
            }
        }
    }

    fn create_lease(&mut self, r: p::CreateLeaseRequest) -> Response {
        let live = self.leases.len()
            + self.snapshots.len()
            + self.containers.len()
            + self.tasks.len()
            + self.logs.len()
            + self.pending.len();
        self.live_at_lease.entry(r.id.clone()).or_insert(live);
        if self.leases.contains_key(&r.id) {
            return Err(Exists);
        }
        let lease = p::Lease {
            id: r.id,
            labels: r.labels,
        };
        self.leases.insert(lease.id.clone(), lease.clone());
        reply(&p::CreateLeaseResponse { lease: Some(lease) })
    }

    fn prepare(&mut self, r: p::PrepareSnapshotRequest, lease: Option<&str>) -> Response {
        if let Some(id) = lease {
            if !self.leases.contains_key(id) {
                return Err(Missing);
            }
            // An existing key joins the lease even on AlreadyExists.
            self.pins
                .entry(id.to_owned())
                .or_default()
                .insert(r.key.clone());
        }
        if self.snapshots.contains_key(&r.key) {
            return Err(Exists);
        }
        self.snapshots.insert(
            r.key.clone(),
            p::SnapshotInfo {
                name: r.key.clone(),
                kind: p::SNAPSHOT_ACTIVE,
                labels: r.labels,
            },
        );
        self.collect();
        let mount = p::Mount {
            r#type: "overlay".into(),
            source: r.key,
            ..p::Mount::default()
        };
        reply(&p::PrepareSnapshotResponse {
            mounts: vec![mount],
        })
    }

    fn create_container(
        &mut self,
        request: p::CreateContainerRequest,
        fault: Option<Fault>,
    ) -> Response {
        let c = request.container.ok_or(Invalid)?;
        if self.containers.contains_key(&c.id) || self.pending.contains_key(&c.id) {
            return Err(Exists);
        }
        // Metadata creation does not require a live lease or snapshot.
        self.collect();
        let entries = if fault == Some(Fault::DelayedContainer) {
            &mut self.pending
        } else {
            &mut self.containers
        };
        entries.insert(c.id.clone(), c.clone());
        reply(&p::CreateContainerResponse { container: Some(c) })
    }

    fn get_container(&mut self, id: String) -> Response {
        if let Some(late) = self.pending.remove(&id) {
            self.published_late.push(id.clone());
            self.containers.insert(id, late);
            return Err(Missing);
        }
        let container = self.containers.get(&id).ok_or(Missing)?.clone();
        reply(&p::GetContainerResponse {
            container: Some(container),
        })
    }

    fn update_container(&mut self, r: p::UpdateContainerRequest) -> Response {
        let c = r.container.ok_or(Invalid)?;
        let labels = &mut self.containers.get_mut(&c.id).ok_or(Missing)?.labels;
        for path in r.update_mask.ok_or(Invalid)?.paths {
            let key = path.strip_prefix("labels.").ok_or(Invalid)?;
            match c.labels.get(key).filter(|value| !value.is_empty()) {
                Some(value) => {
                    labels.insert(key.to_owned(), value.clone());
                }
                None => {
                    labels.remove(key);
                }
            }
        }
        reply(&p::Empty {})
    }

    fn create_task(&mut self, r: p::CreateTaskRequest, fault: Option<Fault>) -> Response {
        let id = r.container_id;
        let c = self.containers.get(&id).ok_or(Missing)?;
        if self.tasks.contains_key(&id) {
            return Err(Exists);
        }
        if !self.snapshots.contains_key(&c.snapshot_key) {
            return Err(Missing);
        }
        let pid = u32::try_from(self.reached[&Rpc::CreateTask]).map_err(|_| Rejected::TooLarge)?;
        self.logs.insert(r.stdout);
        if fault == Some(Fault::RejectTask) {
            return Err(Rejected::Unknown);
        }
        if let Some(Fault::DelayedTask { invisible }) = fault {
            self.invisible.insert(id.clone(), invisible);
        }
        self.tasks.insert(
            id.clone(),
            p::Process {
                id: id.clone(),
                pid,
                status: CREATED,
                ..p::Process::default()
            },
        );
        reply(&p::CreateTaskResponse {
            container_id: id,
            pid,
        })
    }

    fn start_task(&mut self, id: &str, fault: Option<Fault>) -> Response {
        let task = self.tasks.get_mut(id).ok_or(Missing)?;
        if task.status != CREATED {
            return Err(Conflict);
        }
        task.status = if fault == Some(Fault::ExitAfterStart) {
            STOPPED
        } else {
            RUNNING
        };
        reply(&p::StartResponse { pid: task.pid })
    }

    fn get_task(&mut self, id: String) -> Response {
        if let Some(left) = self.invisible.remove(&id) {
            if let Some(rest) = NonZeroU32::new(left.get() - 1) {
                self.invisible.insert(id, rest);
            }
            return Err(Missing);
        }
        let process = self.tasks.get(&id).ok_or(Missing)?.clone();
        reply(&p::GetTaskResponse {
            process: Some(process),
        })
    }

    fn wait_task(&self, id: &str) -> Response {
        let task = self.tasks.get(id).ok_or(Missing)?;
        if task.status != STOPPED {
            return Err(Conflict);
        }
        reply(&p::WaitResponse {
            exit_status: task.exit_status,
            exited_at: None,
        })
    }

    fn delete_task(&mut self, id: String) -> Response {
        if self.tasks.get(&id).ok_or(Missing)?.status == RUNNING {
            return Err(Conflict);
        }
        let task = self.tasks.remove(&id).ok_or(Missing)?;
        self.invisible.remove(&id);
        reply(&p::DeleteTaskResponse {
            id,
            pid: task.pid,
            exit_status: task.exit_status,
            exited_at: None,
        })
    }
}
