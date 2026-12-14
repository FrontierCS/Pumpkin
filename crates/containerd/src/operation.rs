//! One tracked container lifecycle operation over a connected, nonblocking stream.
//! The caller supplies monotonic time and performs each requested ownership or filesystem action.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use stdx::reactor::Interest;

pub use crate::containers::Labels;
use crate::containers::{self, KILL_WAIT_TIMEOUT, create, ownership, remove};
use crate::transport::{self, Connection};
use crate::{ContainerSummary, Creation, RunConfig, TaskState};

pub struct Operation<S> {
    action: Action,
    connection: Connection<S>,
    by: Duration,
    call_by: Duration,
}

enum Action {
    Create(create::Create),
    Confirm(ownership::Confirmation),
    Remove(remove::Remove),
}

pub enum Step<'a> {
    /// More work is runnable without waiting for the socket.
    Again,
    /// Resume on readiness or at this absolute deadline, whichever comes first.
    Wait(Interest, Duration),
    /// Persist before stepping again. On failure stop with [`Operation::checkpoint_failed`].
    Checkpoint(Creation),
    /// Confirm ownership and supply the optional log path through [`Operation::checked`].
    Check(&'a Labels),
    /// Remove this log and report the result through [`Operation::unlinked`].
    Unlink(&'a Path),
    Done(Result<(), String>),
}

impl<S: Read + Write> Operation<S> {
    pub fn create(
        stream: S,
        namespace: &str,
        config: &RunConfig,
        owner_label: &str,
        timestamp: Timestamp,
        by: Duration,
    ) -> Result<Self, String> {
        let create = create::Create::new(namespace, config, Some(owner_label), timestamp)?;
        Ok(Self::new(stream, namespace, Action::Create(create), by))
    }

    /// Cleanup can begin after a timely verdict has exhausted the work deadline.
    pub fn remove(stream: S, namespace: &str, id: &str, now: Duration) -> Self {
        let by = now.saturating_add(crate::containers::REMOVE_TIMEOUT);
        Self::new(
            stream,
            namespace,
            Action::Remove(remove::Remove::new(id)),
            by,
        )
    }

    /// Use one deadline for the ownership check and any pending-label update.
    pub fn confirm(
        stream: S,
        namespace: &str,
        id: &str,
        operation: Creation,
        owner_label: &str,
        owner: &str,
        now: Duration,
    ) -> Self {
        let check = ownership::Confirmation::new(id, operation, owner_label, owner);
        Self::new(
            stream,
            namespace,
            Action::Confirm(check),
            now.saturating_add(transport::CALL_TIMEOUT),
        )
    }

    fn new(stream: S, namespace: &str, action: Action, by: Duration) -> Self {
        Self {
            action,
            connection: Connection::new(stream, namespace),
            by,
            call_by: by,
        }
    }

    /// Expire this call and any subsequent sends. Continue stepping to restore
    /// the prior checkpoint if the last request was only partially written.
    pub fn cancel(&mut self, now: Duration) {
        self.by = self.by.min(now);
        self.call_by = self.call_by.min(now);
    }

    /// Keep stepping through [`Step::Done`] even on expiry. An incomplete send
    /// can require a final checkpoint to restore the previous ownership record.
    pub fn step(&mut self, now: Duration) -> Step<'_> {
        if let Some(progress) = self.connection.step(self.call_by.checked_sub(now)) {
            match progress {
                transport::Step::Again => return Step::Again,
                transport::Step::Wait(interest) => return Step::Wait(interest, self.call_by),
                transport::Step::Done(reply) => match &mut self.action {
                    Action::Create(create) => create.replied(reply),
                    Action::Confirm(check) => {
                        if let Err(why) = check.replied(reply) {
                            return Step::Done(Err(why));
                        }
                    }
                    Action::Remove(remove) => remove.replied(reply),
                },
            }
        }
        self.call_by = self.by;
        let call = match &mut self.action {
            Action::Create(create) => match create.step() {
                create::Step::Send(call) => call,
                create::Step::Release(id) => containers::delete_lease_call(&id),
                create::Step::Checkpoint(at) => return Step::Checkpoint(at),
                create::Step::Done(result) => return Step::Done(result),
            },
            Action::Confirm(check) => match check.request() {
                Some(call) => call,
                None => return Step::Done(Ok(())),
            },
            Action::Remove(remove) => match remove.step() {
                remove::Step::Send(call) => call,
                remove::Step::WaitKilled(call) => {
                    self.call_by = self.by.min(now.saturating_add(KILL_WAIT_TIMEOUT));
                    call
                }
                remove::Step::Check(labels) => return Step::Check(labels),
                remove::Step::Unlink(log) => return Step::Unlink(log),
                remove::Step::Done(result) => return Step::Done(result),
            },
        };
        self.connection.start(call);
        Step::Again
    }

    pub fn checkpoint_failed(&self, why: String) -> String {
        let Action::Create(create) = &self.action else {
            unreachable!("only creation requests a checkpoint")
        };
        create.checkpoint_failed(why)
    }

    pub fn checked(&mut self, result: Result<Option<PathBuf>, String>) {
        self.removal().checked(result);
    }

    pub fn unlinked(&mut self, result: Result<(), String>) {
        self.removal().unlinked(result);
    }

    fn removal(&mut self) -> &mut remove::Remove {
        let Action::Remove(remove) = &mut self.action else {
            unreachable!("only removal checks ownership and unlinks logs")
        };
        remove
    }
}

/// One task inspection, on a connection separate from creation or removal.
pub struct Status<S> {
    connection: Connection<S>,
    id: String,
    by: Duration,
}

pub enum QueryStep<T> {
    Again,
    Wait(Interest, Duration),
    Done(Result<T, String>),
}

impl<S: Read + Write> Status<S> {
    pub fn new(stream: S, namespace: &str, id: &str, by: Duration) -> Self {
        let mut connection = Connection::new(stream, namespace);
        connection.start(remove::get_task(id));
        Self {
            connection,
            id: id.to_owned(),
            by,
        }
    }

    pub fn step(&mut self, now: Duration) -> QueryStep<Option<TaskState>> {
        query(&mut self.connection, self.by, now, |reply| {
            remove::task(reply, &self.id)
        })
    }
}

pub struct Containers<S> {
    connection: Connection<S>,
    by: Duration,
}

impl<S: Read + Write> Containers<S> {
    pub fn new(stream: S, namespace: &str, filter: &str, now: Duration) -> Self {
        let mut connection = Connection::new(stream, namespace);
        connection.start(containers::containers_call(filter));
        Self {
            connection,
            by: now.saturating_add(transport::CALL_TIMEOUT),
        }
    }

    pub fn step(&mut self, now: Duration) -> QueryStep<Vec<ContainerSummary>> {
        query(&mut self.connection, self.by, now, containers::listed)
    }
}

fn query<S: Read + Write, T>(
    connection: &mut Connection<S>,
    by: Duration,
    now: Duration,
    decode: impl FnOnce(crate::rpc::Reply) -> Result<T, String>,
) -> QueryStep<T> {
    match connection.step(by.checked_sub(now)) {
        Some(transport::Step::Again) => QueryStep::Again,
        Some(transport::Step::Wait(interest)) => QueryStep::Wait(interest, by),
        Some(transport::Step::Done(reply)) => QueryStep::Done(decode(reply)),
        None => QueryStep::Done(Err("the query has already ended".into())),
    }
}

pub struct Inventory<S> {
    connection: Connection<S>,
    list: crate::containers::ownership::List,
    by: Duration,
}

impl<S: Read + Write> Inventory<S> {
    pub fn new(stream: S, namespace: &str, filter: &str, now: Duration) -> Self {
        let mut connection = Connection::new(stream, namespace);
        let list = crate::containers::ownership::List::new(filter);
        connection.start(list.request());
        Self {
            connection,
            list,
            by: now.saturating_add(transport::CALL_TIMEOUT),
        }
    }

    pub fn step(&mut self, now: Duration) -> QueryStep<Vec<String>> {
        match self.connection.step(self.by.checked_sub(now)) {
            Some(transport::Step::Again) => QueryStep::Again,
            Some(transport::Step::Wait(interest)) => QueryStep::Wait(interest, self.by),
            Some(transport::Step::Done(reply)) => match self.list.replied(reply) {
                Ok(Some(ids)) => QueryStep::Done(Ok(ids)),
                Ok(None) => {
                    self.connection.start(self.list.request());
                    QueryStep::Again
                }
                Err(why) => QueryStep::Done(Err(why)),
            },
            None => QueryStep::Done(Err("the inventory request already ended".into())),
        }
    }
}
