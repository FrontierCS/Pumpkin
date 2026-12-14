//! One provider operation advances until it needs readiness, a durable
//! checkpoint or another turn on the driver.

use std::time::Duration;

use schema::sandbox::SocketDial;
use stdx::reactor::Interest;

use crate::{Checkpoint, Console, Create, Created, ImageRef, Role, RunTag, SandboxId, UnixTime};

pub struct Time {
    /// The host monotonic timestamp at `now`, for external phase measurements.
    pub machine: Duration,
    pub now: Duration,
    pub by: Duration,
    pub unix: UnixTime,
}

impl Time {
    pub fn create_by(&self, request: &Create) -> Duration {
        self.by
            .min(self.now.saturating_add(request.by.since(self.unix)))
    }
}

pub struct Pending<'a, T> {
    pub source: Source,
    pub operation: Box<dyn Operation<T> + 'a>,
}

pub enum Source {
    #[cfg(all(target_os = "linux", feature = "live"))]
    Socket(std::rc::Rc<dyn std::os::fd::AsFd>),
    Simulated(Box<dyn Fn(Interest) -> bool>),
}

impl Source {
    pub fn simulated(&self) -> Option<&dyn Fn(Interest) -> bool> {
        match self {
            Self::Simulated(ready) => Some(ready.as_ref()),
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Socket(_) => None,
        }
    }
}

pub type Step<'a, T> = Action<'a, Result<T, String>>;

pub enum Action<'a, T> {
    Again,
    Wait(Interest, Duration),
    Checkpoint(Checkpoint<'a>),
    Done(T),
}

impl<'a, T> Action<'a, T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Action<'a, U> {
        match self {
            Self::Again => Action::Again,
            Self::Checkpoint(at) => Action::Checkpoint(at),
            Self::Wait(interest, by) => Action::Wait(interest, by),
            Self::Done(value) => Action::Done(f(value)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Input {
    Advance(Duration),
    Cancel(Duration),
}

impl Input {
    pub fn now(self) -> Duration {
        match self {
            Self::Advance(now) | Self::Cancel(now) => now,
        }
    }
}

pub trait Operation<T> {
    /// Keep stepping a cancelled operation to completion. A dispatched request
    /// can still need I/O to restore ownership or arm a shutdown timer.
    fn step(&mut self, input: Input) -> Step<'_, T>;
    fn checkpoint_failed(&self, why: String) -> String {
        why
    }
}

pub trait Plan<'p>: Operations<'p> {
    /// Checkpoint the local sandbox ID before dispatch. Return only the ID
    /// in the last checkpoint.
    fn create(
        &self,
        request: &Create,
        dial: SocketDial,
        time: Time,
    ) -> Result<Pending<'p, Created>, String>;
}

pub trait Operations<'p> {
    fn locate(
        &self,
        _run: &RunTag,
        _name: &schema::ir::Name,
    ) -> Result<Pending<'p, SandboxId>, String> {
        Err("this plan cannot locate a launch by name".into())
    }

    fn inventory(&self, run: &RunTag, now: Duration)
    -> Result<Pending<'p, Vec<SandboxId>>, String>;
    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &serde_json::Value,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String>;
    fn console(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, Console>, String>;
    fn ended(&self, id: &SandboxId, time: Time) -> Result<Pending<'p, bool>, String>;
    fn delete(
        &self,
        run: &RunTag,
        id: &SandboxId,
        now: Duration,
    ) -> Result<Pending<'p, ()>, String>;
}

pub trait Prepare {
    fn prepare<'p>(
        &'p self,
        run: &RunTag,
        role: &Role,
        image: &ImageRef,
    ) -> Result<Box<dyn Plan<'p> + 'p>, String>;
}
