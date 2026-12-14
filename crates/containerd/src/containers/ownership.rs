//! Discovery and ownership checks for partially created containers.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{
    CONTAINER_LABEL, Labels, PATH_CONTAINERS_GET, PATH_LEASES_LIST, PATH_SNAPSHOTS_LIST,
    PENDING_LABEL, clear_pending_call, list_call, listed, pending_cleared,
};
use crate::SNAPSHOTTER;
use crate::h2::Stream;
use crate::proto::{
    Container, GetContainerRequest, GetContainerResponse, ListLeasesRequest, ListLeasesResponse,
    ListSnapshotsRequest, ListSnapshotsResponse,
};
use crate::rpc::{Call, Reply, decode};
use crate::transport::{GrpcCode, MAX_DECODING_BYTES, Session, format_status};

/// The creation checkpoint that determines what cleanup must confirm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Creation {
    NotStarted,
    Lease,
    /// No task creation is still in flight, even if a rejected call left a task.
    Container,
    Task,
}

pub(crate) fn confirm_on<S: Stream>(
    session: &mut Session<'_, S>,
    id: &str,
    operation: Creation,
    owner_label: &str,
    owner: &str,
    by: S::Deadline,
) -> Result<(), String> {
    let mut check = Confirmation::new(id, operation, owner_label, owner);
    while let Some(call) = check.request() {
        check.replied(session.send(call, by))?;
    }
    Ok(())
}

pub(crate) struct Confirmation {
    id: String,
    stage: Check,
}

enum Check {
    Ownership {
        operation: Creation,
        label: String,
        owner: String,
    },
    Clear,
    Done,
}

impl Confirmation {
    pub(crate) fn new(id: &str, operation: Creation, label: &str, owner: &str) -> Self {
        Self {
            id: id.to_owned(),
            stage: Check::Ownership {
                operation,
                label: label.to_owned(),
                owner: owner.to_owned(),
            },
        }
    }

    pub(crate) fn request(&self) -> Option<Call> {
        Some(match self.stage {
            Check::Ownership {
                operation: Creation::NotStarted,
                ..
            }
            | Check::Done => return None,
            Check::Ownership {
                operation: Creation::Lease,
                ..
            } => get_lease(&self.id),
            Check::Ownership { .. } => get_container(&self.id),
            Check::Clear => clear_pending_call(&self.id),
        })
    }

    pub(crate) fn replied(&mut self, reply: Reply) -> Result<(), String> {
        let id = self.id.as_str();
        let Check::Ownership {
            operation,
            label,
            owner,
        } = std::mem::replace(&mut self.stage, Check::Done)
        else {
            return pending_cleared(reply, id);
        };
        let labels = match operation {
            Creation::NotStarted => unreachable!("an unsent create needs no confirmation"),
            Creation::Lease => lease(reply, id)?,
            Creation::Container | Creation::Task => container(reply, id)?.map(|entry| entry.labels),
        };
        let Some(labels) =
            labels.filter(|labels| belongs(labels, id) && labels.get(&label) == Some(&owner))
        else {
            return Err(format!(
                "cannot confirm {operation:?} for `{id}` owned by `{owner}`: no matching ownership metadata"
            ));
        };
        if operation == Creation::Container
            && labels.get(PENDING_LABEL).is_some_and(|value| value == id)
        {
            self.stage = Check::Clear;
        }
        Ok(())
    }
}

pub(super) fn belongs(labels: &Labels, id: &str) -> bool {
    labels.get(CONTAINER_LABEL).is_some_and(|key| key == id)
}

pub(super) fn get_container(id: &str) -> Call {
    Call::new(
        PATH_CONTAINERS_GET,
        &GetContainerRequest { id: id.to_owned() },
    )
}

pub(super) fn container(reply: Reply, id: &str) -> Result<Option<Container>, String> {
    match decode::<GetContainerResponse>(reply, PATH_CONTAINERS_GET) {
        Ok(found) => found
            .container
            .filter(|entry| entry.id == id)
            .map(Some)
            .ok_or_else(|| format!("containerd answered without the requested container `{id}`")),
        Err(why) if why.code() == Some(GrpcCode::NotFound) => Ok(None),
        Err(why) => Err(format_status(&format!("inspecting container `{id}`"), &why)),
    }
}

pub(super) fn get_lease(id: &str) -> Call {
    Call::new(
        PATH_LEASES_LIST,
        &ListLeasesRequest {
            filters: vec![format!("id=={id:?}")],
        },
    )
}

pub(super) fn lease(reply: Reply, id: &str) -> Result<Option<Labels>, String> {
    let mut leases: ListLeasesResponse = decode(reply, PATH_LEASES_LIST)
        .map_err(|why| format_status(&format!("checking lease `{id}`"), &why))?;
    match leases.leases.pop() {
        None => Ok(None),
        Some(lease) if lease.id == id && leases.leases.is_empty() => Ok(Some(lease.labels)),
        Some(_) => Err(format!("containerd returned unexpected leases for `{id}`")),
    }
}

pub(crate) fn list_owned_on<S: Stream>(
    session: &mut Session<'_, S>,
    filter: &str,
    by: S::Deadline,
) -> Result<Vec<String>, String> {
    let mut list = List::new(filter);
    loop {
        let response = session.send(list.request(), by);
        if let Some(ids) = list.replied(response)? {
            return Ok(ids);
        }
    }
}

pub(crate) struct List {
    filter: String,
    stage: Listing,
    ids: BTreeSet<String>,
}

enum Listing {
    Leases,
    Snapshots,
    Containers,
}

impl List {
    pub(crate) fn new(filter: &str) -> Self {
        Self {
            filter: filter.to_owned(),
            stage: Listing::Leases,
            ids: BTreeSet::new(),
        }
    }

    pub(crate) fn request(&self) -> Call {
        let filters = vec![self.filter.clone()];
        match self.stage {
            Listing::Leases => Call::new(PATH_LEASES_LIST, &ListLeasesRequest { filters }),
            Listing::Snapshots => Call::new(
                PATH_SNAPSHOTS_LIST,
                &ListSnapshotsRequest {
                    snapshotter: SNAPSHOTTER.to_owned(),
                    filters,
                },
            )
            .streaming(MAX_DECODING_BYTES),
            Listing::Containers => list_call(filters),
        }
    }

    pub(crate) fn replied(&mut self, reply: Reply) -> Result<Option<Vec<String>>, String> {
        self.stage = match self.stage {
            Listing::Leases => {
                let leases: ListLeasesResponse = decode(reply, PATH_LEASES_LIST)
                    .map_err(|why| format_status("listing leases", &why))?;
                for lease in leases.leases {
                    if belongs(&lease.labels, &lease.id) {
                        self.ids.insert(lease.id);
                    }
                }
                Listing::Snapshots
            }
            Listing::Snapshots => {
                let snapshots: Vec<ListSnapshotsResponse> =
                    crate::rpc::chunks(reply, PATH_SNAPSHOTS_LIST)
                        .map_err(|why| format_status("listing snapshots", &why))?;
                for info in snapshots.into_iter().flat_map(|chunk| chunk.info) {
                    if belongs(&info.labels, &info.name) {
                        self.ids.insert(info.name);
                    }
                }
                Listing::Containers
            }
            Listing::Containers => {
                self.ids.extend(listed(reply)?.into_iter().map(|c| c.id));
                return Ok(Some(std::mem::take(&mut self.ids).into_iter().collect()));
            }
        };
        Ok(None)
    }
}
