//! The tracked create protocol. The owner persists each checkpoint before stepping again.

use std::mem;

use jiff::Timestamp;

use super::{
    CONTAINER_LABEL, Creation, LABEL_GC_EXPIRE, Labels, PENDING_LABEL, RunConfig,
    clear_pending_call, container_call, container_created, delete_lease_call, file_stdio_uri,
    lease_call, lease_created, lease_deleted, pending_cleared, prepare_call, snapshot_prepared,
    spec, start_call, task_call, task_created, task_started,
};
use crate::rpc::{Call, Reply};
use crate::transport::{GrpcCode, GrpcError, format_status};

pub(crate) enum Step {
    Checkpoint(Creation),
    Send(Call),
    Done(Result<(), String>),
}

pub(crate) struct Create {
    id: String,
    checkpoint: Option<Creation>,
    state: State,
}

enum State {
    Send(Call, Response),
    Waiting(Response),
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
        owner_label: &str,
        now: Timestamp,
    ) -> Result<Self, String> {
        let id = &config.id;
        let owner = config
            .labels
            .get(owner_label)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("container `{id}` needs an owner label `{owner_label}`"))?;
        if config.labels.contains_key(CONTAINER_LABEL)
            || config.labels.contains_key(PENDING_LABEL)
            || owner_label == LABEL_GC_EXPIRE
        {
            return Err(format!("container `{id}` uses a reserved ownership label"));
        }
        let resources = Labels::from([
            (owner_label.to_owned(), owner.clone()),
            (CONTAINER_LABEL.to_owned(), id.clone()),
        ]);
        let mut labels = config.labels.clone();
        labels.insert(CONTAINER_LABEL.to_owned(), id.clone());
        labels.insert(PENDING_LABEL.to_owned(), id.clone());
        let spec = spec(namespace, config, &labels)?;
        let lease = lease_call(id, &resources, now);
        let response = Response::Lease {
            resources,
            parent: config.parent_chain_id.clone(),
            container: container_call(config, spec, labels).leased(id),
            log: file_stdio_uri(&config.log_path),
        };
        Ok(Self {
            id: id.clone(),
            checkpoint: Some(Creation::Lease),
            state: State::Send(lease, response),
        })
    }

    pub(crate) fn step(&mut self) -> Step {
        if let Some(at) = self.checkpoint.take() {
            return Step::Checkpoint(at);
        }
        match mem::replace(&mut self.state, State::Finished) {
            State::Send(call, response) => {
                self.state = State::Waiting(response);
                Step::Send(call)
            }
            State::Done(result) => Step::Done(result),
            State::Waiting(_) | State::Finished => {
                unreachable!("a create advances only after a checkpoint or a reply")
            }
        }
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
                lease_created(reply, id, &resources)?;
                let prepare = prepare_call(id, parent, resources).leased(id);
                State::Send(prepare, Response::Prepare { container, log })
            }
            Response::Prepare { container, log } => {
                let mounts = snapshot_prepared(reply, id)?;
                self.checkpoint = Some(Creation::Container);
                State::Send(container, Response::Container(task_call(id, mounts, log)))
            }
            Response::Container(task) => {
                container_created(reply, id)?;
                State::Send(delete_lease_call(id), Response::Release(task))
            }
            Response::Release(task) => {
                lease_deleted(reply)
                    .map_err(|why| format_status(&format!("releasing lease `{id}`"), &why))?;
                // Tasks/Get may still see no task while the shim is starting.
                self.checkpoint = Some(Creation::Task);
                State::Send(task, Response::Task)
            }
            Response::Task => {
                task_created(reply, id)
                    .map_err(|why| format_status(&format!("creating task `{id}`"), &why))?;
                State::Send(clear_pending_call(id), Response::Clear)
            }
            Response::Clear => {
                pending_cleared(reply, id)?;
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
