//! Operations a workflow body can perform on its host.

use std::num::NonZeroU64;

use crate::ir::{AbsolutePath, Argv, Container, Name};
use crate::sandbox::op::RunnerOutput;

/// An effect on the run's state that a now function's body proposes, which its call applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The call's payload becomes the caller's submission, replacing the last.
    SetSubmission,
    /// Locks the caller's submission and ends its work once its grace has run out.
    EndWork,
}

/// The target of a job's call, as its body drives it. A method's `Err` is why it failed, which
/// ends the call.
pub trait Target {
    /// Waits for a fresh runner to be ready and returns a lease number unique within this call.
    fn runner_open(&mut self, grant: &Name) -> Result<u64, String>;

    /// Copies the target's directory to a new directory in `container` of its runner.
    fn runner_put(
        &mut self,
        grant: &Name,
        lease: u64,
        container: Container,
        tree: AbsolutePath,
        to: AbsolutePath,
    ) -> Result<(), String>;

    /// Copies the file or tree of `container` of the runner into a new directory on the target.
    fn runner_get(
        &mut self,
        grant: &Name,
        lease: u64,
        container: Container,
        from: AbsolutePath,
        to: AbsolutePath,
    ) -> Result<(), String>;

    /// Runs a command in `container` of the runner, and waits for its exit or timeout and both
    /// recorded output streams.
    fn runner_run(
        &mut self,
        grant: &Name,
        lease: u64,
        container: Container,
        argv: Argv,
        timeout_seconds: Option<NonZeroU64>,
    ) -> Result<RunnerOutput, String>;

    /// Waits for deletion of the callback's runner.
    fn runner_close(&mut self, grant: &Name, lease: u64) -> Result<(), String>;

    /// The issuing agent's declared role name, or none in the final body.
    fn caller(&self) -> Option<&str>;

    /// Puts the input at `path`, one file, its parents made. A job's payload has slot zero.
    fn put(&mut self, path: &AbsolutePath, input_slot: usize) -> Result<(), String>;

    /// Runs `argv`, and waits for it to end, whatever its exit status.
    fn run(&mut self, argv: &Argv) -> Result<(), String>;

    /// Runs `argv` with the optional input slot as stdin. Returns its complete UTF-8 stdout,
    /// at most [`crate::sandbox::RESULT_MAX_BYTES`], on exit code zero.
    fn capture(&mut self, argv: &Argv, stdin: Option<usize>) -> Result<String, String>;

    /// The text of the file at `path`.
    fn get(&mut self, path: &AbsolutePath) -> Result<String, String>;
}
