//! A provider describes its next external command. The driver owns its
//! process, its deadline and the bytes returned to the provider.

use std::ffi::OsString;
use std::time::Duration;

use crate::operation::Time;
use crate::{Console, Create, RunTag, SandboxId, Undeleted};

mod jobs;
pub use jobs::{Lookup, call, locate, ready};
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use linux::{execute, execute_interruptible, finish, reaper};

pub struct Command {
    pub program: &'static str,
    pub arguments: Vec<OsString>,
    pub retain_env: &'static [&'static str],
    pub env: Vec<(OsString, OsString)>,
    pub input: Option<Vec<u8>>,
    pub by: Duration,
}

pub struct Failure {
    pub message: String,
    pub cause: Cause,
}

pub enum Cause {
    Unstarted,
    Unwatched,
    Expired,
    TimedOut,
    // A provider parsing a structured error needs the whole reply, even when
    // the diagnostic includes just the end of stderr.
    Exited { code: Option<i32>, stderr: Vec<u8> },
}

pub type Output = Result<Vec<u8>, Failure>;
pub type Pending<'a, T> = Box<dyn Job<T> + 'a>;

pub enum Step<T> {
    Claim(SandboxId),
    /// The launch command explicitly confirmed it never sent the create
    /// request. Resume with `None` to report the startup failure. An unknown
    /// outcome must go straight to `Done` so cleanup can resolve the launch.
    Unsent,
    Run(Command),
    /// Begin or continue admission after claiming an ID. The driver can skip
    /// this stage, cancel its commands or stop during a retry delay. Finish
    /// all safeguards with `Run` before yielding the first `Setup`.
    Setup(Command),
    Sleep(Duration),
    Done(T),
}

/// Implement a job for every launch. Use [`call`] for a single command
/// without a claim, or [`locate`] for a launch lookup with retries.
///
/// Resume a dispatched `Run` or `Setup` exactly once with its result,
/// including a failure to spawn. All other steps resume with `None`.
/// The driver may drop an in-flight startup inspection or console read
/// when it no longer needs the result.
pub trait Job<T> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<T>;
}

pub trait Service<D, C> {
    /// Use the same operations when reopening a run with no launch service.
    fn operations(&self) -> &dyn Operations;

    /// The first command launches the sandbox. Yield one [`Step::Claim`]
    /// as soon as the provider assigns an ID, before any further command.
    /// Pumpkin records the launch name and decides when it can be withdrawn.
    fn start(
        &self,
        create: &Create,
        dial: D,
        time: Time,
    ) -> Result<Pending<'_, Result<C, String>>, String>;
}

pub enum List<'a> {
    /// Identify sandboxes known to have ended and unable to meet the gateway.
    /// The driver checks only these IDs. An omitted sandbox may still be starting.
    Ended(&'a [SandboxId]),
    /// All sandboxes to check for cleanup, as in [`crate::Sweep::list`].
    Inventory,
}

pub trait Operations {
    /// Return the provider ID for this run's unique launch name, or an
    /// error if ownership cannot be established before the lookup expires.
    fn locate(
        &self,
        run: &RunTag,
        name: &schema::ir::Name,
    ) -> Pending<'_, Result<SandboxId, String>>;

    /// Resolve a pending allocation from an older record as in [`crate::Sweep::confirm`].
    fn confirm(
        &self,
        _run: &RunTag,
        _id: &SandboxId,
        _token: &serde_json::Value,
    ) -> Result<Pending<'_, Result<(), String>>, String> {
        Err("this provider cannot resolve the pending create".into())
    }

    fn list(&self, run: &RunTag, which: List<'_>) -> Pending<'_, Result<Vec<SandboxId>, String>>;
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Pending<'_, Result<(), Undeleted>>;
    fn console(&self, run: &RunTag, id: &SandboxId) -> Pending<'_, Result<Console, String>>;
}
