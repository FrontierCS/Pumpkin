use std::time::{Duration, Instant};

use schema::ir::Name;
use stdx::process::{self, Bound, Echo, Environment, Run};

use super::{Cause, Command, Failure, Operations, Output, Pending, Step};
use crate::{RunTag, SandboxId, Sweep, Undeleted};

impl Command {
    pub fn process(&self) -> std::process::Command {
        let mut command = process::command(self.program, Environment::Only(self.retain_env));
        command
            .args(&self.arguments)
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        command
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
    let mut process = command.process();
    let mut how = Run::new(Bound::Within(command.by.saturating_sub(now)), Echo::Silent);
    if let Some(input) = &command.input {
        how = how.input(input);
    }
    Ok(process::run(&mut process, how)?.stdout)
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
        Ok(finish(self.0.list(run))?
            .into_iter()
            .map(|entry| entry.id)
            .collect())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        finish(self.0.delete(run, ids))
    }
}

fn finish<T>(mut job: Pending<'_, T>) -> T {
    let began = Instant::now();
    let mut response = None;
    loop {
        match job.step(began.elapsed(), response.take()) {
            Step::Claim(_) => unreachable!("a sweep never creates a sandbox"),
            Step::Run(command) => response = Some(execute(&command, began.elapsed())),
            Step::Sleep(until) => std::thread::sleep(until.saturating_sub(began.elapsed())),
            Step::Done(value) => return value,
        }
    }
}
