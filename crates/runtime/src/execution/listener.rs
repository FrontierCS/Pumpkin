//! The listener must exist before a local launch. Close its descriptor on
//! acceptance and retire the pathname before handing the stream to the owner.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use provider::Create;
use provider::operation::Time;
use schema::ir::Name;
use schema::sandbox::SocketDial;

use super::provision::Provision;
use super::{Ready, Which, register};
use crate::sandbox::StartFailure;

#[derive(Default)]
pub(super) struct Listeners(BTreeMap<u64, State>);

enum State {
    Opening {
        which: Which,
        create: Box<Create>,
        by: Duration,
    },
    Bound(PathBuf),
    Retiring(PathBuf, After),
    Removing(After),
}

impl State {
    fn retire(&mut self) {
        match self {
            Self::Bound(path) => *self = Self::Retiring(std::mem::take(path), After::Discard),
            Self::Retiring(_, then) | Self::Removing(then) => *then = After::Discard,
            Self::Opening { .. } => {}
        }
    }
}

enum After {
    Admit,
    Discard,
}

pub(super) enum Request {
    Bind(u64, Name),
    Unlink(u64, PathBuf),
}

pub(super) struct Bound<L> {
    pub dial: SocketDial,
    pub path: PathBuf,
    pub listener: L,
}

pub(super) enum Completion<L> {
    Bound(u64, Result<Bound<L>, String>),
    Removed(u64, Result<(), String>),
}

impl Listeners {
    pub(super) fn open(&mut self, id: u64, which: Which, create: Create, by: Duration) {
        register(
            &mut self.0,
            id,
            State::Opening {
                which,
                create: Box::new(create),
                by,
            },
        );
    }

    // The caller has at most one request in flight.
    pub(super) fn next(&mut self) -> Option<Request> {
        self.0.iter_mut().find_map(|(&id, state)| match state {
            State::Opening { create, .. } => Some(Request::Bind(id, create.name.clone())),
            State::Retiring(path, after) => {
                let path = std::mem::take(path);
                *state = State::Removing(std::mem::replace(after, After::Discard));
                Some(Request::Unlink(id, path))
            }
            _ => None,
        })
    }

    pub(super) fn accept(&mut self, id: u64) {
        let Some(State::Bound(path)) = self.0.remove(&id) else {
            unreachable!("only a bound listener can accept a connection");
        };
        self.0.insert(id, State::Retiring(path, After::Admit));
    }

    pub(super) fn cancel(&mut self, id: u64) -> Option<Ready> {
        match self.0.get_mut(&id)? {
            State::Opening { .. } => {
                self.0.remove(&id);
                let why = StartFailure::Released("the sandbox was stopped before creation".into());
                Some(Ready::StartFailed(id, why))
            }
            State::Retiring(_, then) | State::Removing(then) if matches!(then, After::Admit) => {
                *then = After::Discard;
                Some(Ready::AdmissionFailed(
                    id,
                    "the sandbox was stopped during admission".into(),
                ))
            }
            _ => {
                self.close(id);
                None
            }
        }
    }

    pub(super) fn close(&mut self, id: u64) {
        if let Some(state @ State::Bound(_)) = self.0.get_mut(&id) {
            state.retire();
        }
    }

    pub(super) fn drain(&mut self) {
        self.0.retain(|_, state| {
            state.retire();
            !matches!(state, State::Opening { .. })
        });
    }

    pub(super) fn idle(&self) -> bool {
        self.0.is_empty()
    }
}

impl<'p, C: 'p> Provision<'p, C> {
    pub(super) fn listener<L>(
        &mut self,
        done: Completion<L>,
        connection: impl FnOnce(L) -> C,
        mut time: Time,
        logged: &mut Vec<crate::Entry>,
    ) -> Result<Option<Ready>, String> {
        match done {
            Completion::Bound(id, result) => {
                // Cancellation can retire the slot while the worker is binding.
                let Some(State::Opening { which, create, by }) = self.listeners.0.remove(&id)
                else {
                    if let Ok(Bound { path, .. }) = result {
                        self.listeners
                            .0
                            .insert(id, State::Retiring(path, After::Discard));
                    }
                    return Ok(None);
                };
                let started = result.and_then(
                    |Bound {
                         dial,
                         path,
                         listener,
                     }| {
                        self.listeners.0.insert(id, State::Bound(path));
                        time.by = by;
                        if time.now >= by {
                            return Err(
                                "the sandbox reached its startup deadline before creation".into()
                            );
                        }
                        self.create(id, which, &create, dial, connection(listener), time)
                    },
                );
                if let Err(reason) = started {
                    self.listeners.close(id);
                    return Ok(Some(Ready::StartFailed(id, StartFailure::Released(reason))));
                }
                Ok(None)
            }
            Completion::Removed(id, result) => {
                let Some(State::Removing(after)) = self.listeners.0.remove(&id) else {
                    return Err("missing socket removal".into());
                };
                Ok(match (after, result) {
                    (After::Admit, Ok(())) => Some(Ready::Connected(id)),
                    (After::Admit, Err(reason)) => Some(Ready::AdmissionFailed(id, reason)),
                    (After::Discard, removed) => {
                        // A stale pathname must not interrupt a pending rollback or deletion.
                        if let Err(why) = removed {
                            logged.push(crate::Entry::Note(why));
                        }
                        None
                    }
                })
            }
        }
    }
}
