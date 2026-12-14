//! One create sequence, with either journal recovery or rollback on the instance.

use std::mem;

use jiff::Timestamp;

use super::{
    CONTAINER_LABEL, Creation, LABEL_GC_EXPIRE, Labels, PENDING_LABEL, RunConfig,
    clear_pending_call, container_call, container_created, file_stdio_uri, lease_call,
    lease_created, lease_deleted, pending_cleared, prepare_call, snapshot_prepared, spec,
    start_call, task_call, task_created, task_started,
};
use crate::rpc::{Call, Reply};
use crate::transport::{GrpcCode, GrpcError, format_status};

pub(crate) enum Step {
    Checkpoint(Creation),
    Send(Call),
    Release(String),
    Done(Result<(), String>),
}

pub(crate) struct Create {
    id: String,
    checkpoint: Option<Creation>,
    state: State,
    pub(super) recovery: Recovery,
}

// Only a successful Containers/Create reply lets the instance remove the
// container on failure. A lost reply could hide a collision with another container.
pub(super) enum Recovery {
    Journal,
    Unclaimed,
    Lease(String),
    Container,
}

impl Recovery {
    fn requested<'a>(&self, id: &'a str) -> &'a str {
        // On a dedicated instance the daemon assigns a temporary lease ID.
        if matches!(self, Self::Journal) {
            id
        } else {
            ""
        }
    }
}

enum State {
    Send(Call, Response),
    Waiting(Response),
    Pinned(Call),
    Done(Result<(), String>),
    Finished,
}

enum Response {
    Lease {
        resources: Labels,
        parent: String,
        container: Call,
        log: String,
    },
    Prepare {
        container: Call,
        log: String,
    },
    Container(Call),
    Release(Call),
    Task,
    Clear,
    Start,
}

impl Create {
    pub(crate) fn new(
        namespace: &str,
        config: &RunConfig,
        owner_label: Option<&str>,
        now: Timestamp,
    ) -> Result<Self, String> {
        let id = &config.id;
        let mut labels = config.labels.clone();
        let (resources, recovery) = match owner_label {
            Some(label) => (tracked(&mut labels, label, id)?, Recovery::Journal),
            None => (Labels::new(), Recovery::Unclaimed),
        };
        let spec = spec(namespace, config, &labels)?;
        let lease = lease_call(recovery.requested(id), &resources, now);
        let response = Response::Lease {
            resources,
            parent: config.parent_chain_id.clone(),
            container: container_call(config, spec, labels),
            log: file_stdio_uri(&config.log_path),
        };
        Ok(Self {
            id: id.clone(),
            recovery,
            checkpoint: Some(Creation::Lease),
            state: State::Send(lease, response),
        })
    }

    pub(crate) fn step(&mut self) -> Step {
        if let Some(at) = self.checkpoint.take()
            && matches!(self.recovery, Recovery::Journal)
        {
            return Step::Checkpoint(at);
        }
        match mem::replace(&mut self.state, State::Finished) {
            State::Send(call, response) => {
                self.state = State::Waiting(response);
                Step::Send(call)
            }
            State::Pinned(task) => {
                self.state = State::Waiting(Response::Release(task));
                let lease = match &mut self.recovery {
                    Recovery::Journal => self.id.clone(),
                    Recovery::Lease(lease) => {
                        let lease = mem::take(lease);
                        self.recovery = Recovery::Container;
                        lease
                    }
                    _ => unreachable!("a new container holds a lease"),
                };
                Step::Release(lease)
            }
            State::Done(result) => Step::Done(result),
            State::Waiting(_) | State::Finished => {
                unreachable!("a create advances only after a checkpoint or a reply")
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(super) fn released(&mut self) {
        let State::Waiting(Response::Release(task)) =
            mem::replace(&mut self.state, State::Finished)
        else {
            unreachable!("lease release follows container creation")
        };
        self.state = self.create_task(task);
    }

    fn create_task(&mut self, task: Call) -> State {
        // Tasks/Get may still see no task while the shim is starting.
        self.checkpoint = Some(Creation::Task);
        State::Send(task, Response::Task)
    }

    pub(crate) fn checkpoint_failed(&self, why: String) -> String {
        match &self.state {
            State::Done(Err(reason)) => format!("{reason}; rollback failed: {why}"),
            _ => why,
        }
    }

    pub(crate) fn replied(&mut self, reply: Reply) {
        let State::Waiting(response) = mem::replace(&mut self.state, State::Finished) else {
            unreachable!("only a sent create RPC takes a reply")
        };
        if let Err(failure) = &reply {
            self.checkpoint = match response {
                Response::Lease { .. } => failure.unsent.then_some(Creation::NotStarted),
                Response::Container(_) => failure.unsent.then_some(Creation::Lease),
                // A completed rejection can leave a task, but no create still in flight.
                // Persist that fact before cleanup clears the daemon's pending label.
                Response::Task => {
                    (failure.unsent || completed(&failure.error)).then_some(Creation::Container)
                }
                Response::Prepare { .. }
                | Response::Release(_)
                | Response::Clear
                | Response::Start => None,
            };
        }
        self.state = self
            .advance(response, reply)
            .unwrap_or_else(|why| State::Done(Err(why)));
    }

    fn advance(&mut self, response: Response, reply: Reply) -> Result<State, String> {
        let id = &self.id;
        Ok(match response {
            Response::Lease {
                resources,
                parent,
                container,
                log,
            } => {
                let lease = lease_created(reply, self.recovery.requested(id), &resources)?;
                let prepare = prepare_call(id, parent, resources).leased(&lease);
                let container = container.leased(&lease);
                if matches!(self.recovery, Recovery::Unclaimed) {
                    self.recovery = Recovery::Lease(lease);
                }
                State::Send(prepare, Response::Prepare { container, log })
            }
            Response::Prepare { container, log } => {
                let mounts = snapshot_prepared(reply, id)?;
                self.checkpoint = Some(Creation::Container);
                State::Send(container, Response::Container(task_call(id, mounts, log)))
            }
            Response::Container(task) => {
                container_created(reply, id)?;
                State::Pinned(task)
            }
            Response::Release(task) => {
                lease_deleted(reply)
                    .map_err(|why| format_status(&format!("releasing lease `{id}`"), &why))?;
                self.create_task(task)
            }
            Response::Task | Response::Clear => {
                if matches!(response, Response::Task) {
                    task_created(reply, id)
                        .map_err(|why| format_status(&format!("creating task `{id}`"), &why))?;
                    if matches!(self.recovery, Recovery::Journal) {
                        return Ok(State::Send(clear_pending_call(id), Response::Clear));
                    }
                } else {
                    pending_cleared(reply, id)?;
                }
                State::Send(start_call(id), Response::Start)
            }
            Response::Start => State::Done(task_started(reply, id)),
        })
    }
}

fn completed(error: &GrpcError) -> bool {
    matches!(error, GrpcError::Status(status) if status.received
        && !matches!(status.code, GrpcCode::DeadlineExceeded | GrpcCode::Cancelled | GrpcCode::Unavailable))
}

fn tracked(labels: &mut Labels, owner_label: &str, id: &str) -> Result<Labels, String> {
    let owner = labels
        .get(owner_label)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("container `{id}` needs an owner label `{owner_label}`"))?;
    if labels.contains_key(CONTAINER_LABEL)
        || labels.contains_key(PENDING_LABEL)
        || owner_label == LABEL_GC_EXPIRE
    {
        return Err(format!("container `{id}` uses a reserved ownership label"));
    }
    let resources = Labels::from([
        (owner_label.to_owned(), owner.clone()),
        (CONTAINER_LABEL.to_owned(), id.to_owned()),
    ]);
    labels.insert(CONTAINER_LABEL.to_owned(), id.to_owned());
    labels.insert(PENDING_LABEL.to_owned(), id.to_owned());
    Ok(resources)
}
