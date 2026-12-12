//! Operations a workflow body can perform on its host.

use std::io::{self, Write};
use std::num::NonZeroU64;

use serde::Serialize;

use crate::ir::{AbsolutePath, Argv, Container, Name};
use crate::sandbox::op::RunnerOutput;
use crate::sandbox::{RESULT_MAX_BYTES, RESULT_MAX_DEPTH};

/// Check the returned dict as it will appear in a reply, before copying its contents.
/// `depth` counts nested arrays and objects, including the dict itself.
pub fn check_return(dict: &impl Serialize, depth: usize) -> Result<(), String> {
    if depth > RESULT_MAX_DEPTH {
        return Err(format!(
            "the body's return nests lists, tuples and dicts more than {RESULT_MAX_DEPTH} \
             deep, its dict included: nest them at most that deep"
        ));
    }
    let mut bytes = Count(0);
    let result = serde_json::to_writer(&mut bytes, dict);
    if bytes.0 <= RESULT_MAX_BYTES {
        return result.map_err(|error| error.to_string());
    }
    let size = if result.is_ok() {
        bytes.0.to_string()
    } else {
        format!("at least {}", bytes.0)
    };
    Err(format!(
        "the body's return takes {size} bytes as JSON, over the limit of \
         {RESULT_MAX_BYTES}: return at most that"
    ))
}

struct Count(u64);

impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        // Keep exact diagnostics for nearby misses. Shared elements can expand exponentially.
        if self.0 > 2 * RESULT_MAX_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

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
