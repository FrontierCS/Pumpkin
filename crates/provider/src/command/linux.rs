use std::time::{Duration, Instant};

use schema::ir::Name;
use stdx::Deadline;
use stdx::process::{self, Bound, Echo, Environment, Run};

use super::{Cause, Command, Failure, List, Operations, Output, Pending, Step};
use crate::{RunTag, SandboxId, Sweep, Undeleted};

impl Command {
    pub fn process(&self) -> std::process::Command {
        let mut command = process::command(self.program, Environment::Only(self.retain_env));
        command
            .args(&self.arguments)
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        command
    }

    fn options(&self, now: Duration) -> Run<'_> {
        let by = Deadline::after(self.by.saturating_sub(now));
        let how = Run::new(Bound::By(by), Echo::Silent);
        self.input.as_deref().map_or(how, |input| how.input(input))
    }
}

impl From<process::Failure> for Failure {
    fn from(error: process::Failure) -> Self {
        let message = match error {
            process::Failure::Unended { .. } => error.unadvised(),
            _ => error.to_string(),
        };
        let cause = match error {
            process::Failure::Unstarted { .. } => Cause::Unstarted,
            process::Failure::Unwatched { .. } => Cause::Unwatched,
            process::Failure::Unended { started: false, .. } => Cause::Expired,
            process::Failure::Unended { started: true, .. } => Cause::TimedOut,
            process::Failure::Exited { output, .. } => Cause::Exited {
                code: output.status.code(),
                stderr: output.stderr,
            },
        };
        Self { message, cause }
    }
}

pub fn execute(command: &Command, now: Duration) -> Output {
    let how = command.options(now);
    Ok(process::run(&mut command.process(), how)?.stdout)
}

/// Cancellation returns `None` whether it prevented a spawn or stopped a running process.
pub fn execute_interruptible(
    command: &Command,
    now: Duration,
    interrupted: &dyn Fn() -> bool,
) -> Option<Output> {
    let how = command.options(now);
    match process::run_interruptible(&mut command.process(), how, interrupted) {
        Ok(output) => output.map(|output| Ok(output.stdout)),
        Err(error) => Some(Err(error.into())),
    }
}

/// Drive the provider's ordinary operations for standalone cleanup.
pub fn reaper(operations: impl Operations) -> impl Sweep {
    Reaper(operations)
}

struct Reaper<T>(T);

impl<T: Operations> Sweep for Reaper<T> {
    fn locate(&self, run: &RunTag, name: &Name) -> Result<SandboxId, String> {
        finish(self.0.locate(run, name))
    }

    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &serde_json::Value,
    ) -> Result<(), String> {
        finish(self.0.confirm(run, id, token)?)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        finish(self.0.list(run, List::Inventory))
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        finish(self.0.delete(run, ids))
    }
}

/// Finish a non-launching cleanup job on a driver without a running event loop.
pub fn finish<T>(mut job: Pending<'_, T>) -> T {
    let began = Instant::now();
    let mut response = None;
    loop {
        match job.step(began.elapsed(), response.take()) {
            Step::Claim(_) | Step::Unsent | Step::Setup(_) => {
                unreachable!("a sweep never creates a sandbox")
            }
            Step::Run(command) => response = Some(execute(&command, began.elapsed())),
            Step::Sleep(until) => std::thread::sleep(until.saturating_sub(began.elapsed())),
            Step::Done(value) => return value,
        }
    }
}
