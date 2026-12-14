//! Check each requested instance's owner before termination. Keep its hard-end
//! timer until EC2 positively confirms termination.

use std::collections::BTreeSet;
use std::time::Duration;
use std::{fmt, mem};

use provider::command::{Cause, Job, Output, Pending, Step};
use provider::{RunTag, SandboxId, Undeleted};
use serde::Deserialize;
use stdx::Context as _;

use super::{
    CALLS, DESCRIBE_EVERY, InstanceId, LOCATE_TIMEOUT, Reached, State, described, ids_filter,
    timer_name, with_error_code,
};

const TERMINATED_TIMEOUT: Duration = Duration::from_mins(10);
type ResultOfDelete = Result<(), Undeleted>;

struct Delete<'a> {
    reached: &'a Reached,
    run: RunTag,
    phase: Phase,
    checking: BTreeSet<InstanceId>,
    remaining: BTreeSet<InstanceId>,
    ending: BTreeSet<InstanceId>,
    timers: BTreeSet<InstanceId>,
    failures: Vec<(SandboxId, String)>,
}

enum Phase {
    Inspect(Option<Duration>),
    Terminate(InstanceId),
    Wait(Duration),
    Unset(InstanceId),
}

impl Reached {
    pub(super) fn deleting(&self, run: &RunTag, ids: &[SandboxId]) -> Pending<'_, ResultOfDelete> {
        let checking = ids
            .iter()
            .filter_map(|id| InstanceId::try_from(id.as_str().to_owned()).ok())
            .collect();
        Box::new(Delete {
            reached: self,
            run: run.clone(),
            phase: Phase::Inspect(None),
            checking,
            remaining: BTreeSet::new(),
            ending: BTreeSet::new(),
            timers: BTreeSet::new(),
            failures: Vec::new(),
        })
    }
}

impl Job<ResultOfDelete> for Delete<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<ResultOfDelete> {
        let by = now.saturating_add(aws::CALL_TIMEOUT);
        match (mem::replace(&mut self.phase, Phase::Inspect(None)), output) {
            (Phase::Inspect(until), result) => {
                if let Some(step) = self.inspect(now, until, result) {
                    return step;
                }
            }
            (Phase::Terminate(id), Some(output)) => match output {
                Ok(_) => {
                    self.ending.insert(id);
                }
                Err(error) => self.failures.push((
                    id.sandbox(),
                    format!(
                        "instance `{id}` is left, as terminating it failed: {}",
                        error.message
                    ),
                )),
            },
            (Phase::Wait(until), result) => {
                if let Some(step) = self.wait(now, until, result) {
                    return step;
                }
            }
            (Phase::Unset(id), Some(output)) => {
                if let Err(error) = output
                    && !missing_schedule(&error.cause)
                {
                    self.failures.push((
                        id.sandbox(),
                        format!(
                            "deleting terminated instance `{id}`'s timer, schedule `{}/{}`, failed: {}",
                            self.reached.group.0, timer_name(&self.run, &id), error.message
                        ),
                    ));
                }
            }
            _ => unreachable!("a termination or schedule deletion requires a command result"),
        }

        // A batch terminate-instances can reject every instance because of one.
        if let Some(id) = self.remaining.pop_first() {
            let command = self
                .reached
                .command(&CALLS.terminate, &["--instance-ids", &id.0], by);
            self.phase = Phase::Terminate(id);
            return Step::Run(command);
        }
        if !self.ending.is_empty() {
            let until = now.saturating_add(TERMINATED_TIMEOUT);
            self.phase = Phase::Wait(until);
            return Step::Run(self.reached.describe(&[ids_filter(&self.ending)], until));
        }
        if let Some(id) = self.timers.pop_first() {
            let group = &self.reached.group.0;
            let name = timer_name(&self.run, &id);
            let args = ["--group-name", group, "--name", &name];
            let command = with_error_code(self.reached.command(&CALLS.unset_timer, &args, by));
            self.phase = Phase::Unset(id);
            return Step::Run(command);
        }
        Step::Done(Undeleted::of(mem::take(&mut self.failures)))
    }
}

fn missing_schedule(cause: &Cause) -> bool {
    #[derive(Deserialize)]
    #[serde(tag = "Code")]
    enum Missing {
        ResourceNotFoundException,
    }

    let Cause::Exited {
        code: Some(254),
        stderr,
    } = cause
    else {
        return false;
    };
    // Serde also accepts a tagged enum as an array. Only an object has a Code field.
    if let [b'{', ..] = stderr.trim_ascii_start() {
        return serde_json::from_slice::<Missing>(stderr).is_ok();
    }
    // Older clients only have the legacy format. A message can quote a different failure.
    // https://docs.aws.amazon.com/cli/latest/userguide/cli-usage-error-format.html
    let Ok(text) = std::str::from_utf8(stderr) else {
        return false;
    };
    matches!(
        text.trim().split_once(": "),
        Some((
            "An error occurred (ResourceNotFoundException) when calling the DeleteSchedule operation",
            _
        ))
    )
}

impl Delete<'_> {
    fn inspect(
        &mut self,
        now: Duration,
        mut until: Option<Duration>,
        output: Option<Output>,
    ) -> Option<Step<ResultOfDelete>> {
        let poll = output.is_none();
        if let Some(output) = output {
            self.classify(output);
            until.get_or_insert_with(|| now.saturating_add(LOCATE_TIMEOUT));
        }
        if self.checking.is_empty() {
            return None;
        }
        if until.is_some_and(|by| now >= by) {
            for id in mem::take(&mut self.checking) {
                self.failures.push((id.sandbox(), format!(
                    "EC2 did not describe instance `{id}` before the lookup deadline. It may still run"
                )));
            }
            return None;
        }
        self.phase = Phase::Inspect(until);
        let by = until.unwrap_or_else(|| now.saturating_add(aws::CALL_TIMEOUT));
        Some(if poll {
            Step::Run(self.reached.describe(&[ids_filter(&self.checking)], by))
        } else {
            Step::Sleep(by.min(now.saturating_add(DESCRIBE_EVERY)))
        })
    }

    fn classify(&mut self, output: Output) {
        let asked = mem::take(&mut self.checking);
        let found = match described(output, &self.run).context(format_args!(
            "looking up {} failed, so those instances were left",
            shown(&asked)
        )) {
            Ok(found) => found,
            Err(why) => {
                self.failures
                    .extend(asked.iter().map(|id| (id.sandbox(), why.clone())));
                return;
            }
        };
        for id in asked {
            let Some(item) = found.get(&id) else {
                self.checking.insert(id);
                continue;
            };
            match item.state {
                // EC2 can drop tags from terminated instances.
                State::Terminated => {
                    self.timers.insert(id);
                }
                _ if !item.ours => self.failures.push((
                    id.sandbox(),
                    format!(
                        "instance `{id}` is no sandbox of run `{}`, so it was left: name only the \
                         run's own, which its list finds",
                        self.run.as_str()
                    ),
                )),
                State::ShuttingDown => {
                    self.ending.insert(id);
                }
                State::Pending | State::Running | State::Stopping | State::Stopped => {
                    self.remaining.insert(id);
                }
            }
        }
    }

    fn wait(
        &mut self,
        now: Duration,
        until: Duration,
        output: Option<Output>,
    ) -> Option<Step<ResultOfDelete>> {
        let poll = output.is_none();
        if let Some(output) = output {
            let waiting = format_args!(
                "waiting for {} to be terminated failed",
                shown(&self.ending)
            );
            let found = match described(output, &self.run).context(waiting) {
                Ok(found) => found,
                Err(why) => {
                    self.fail_wait(&why);
                    return None;
                }
            };
            self.timers.extend(self.ending.extract_if(.., |id| {
                found
                    .get(id)
                    .is_some_and(|item| matches!(item.state, State::Terminated))
            }));
        }
        if self.ending.is_empty() {
            return None;
        }
        if now >= until {
            self.fail_wait(&format!(
                "EC2 didn't describe {} as terminated within {} s of the delete's \
                 terminations: expected it to end each by then, and each may still run",
                shown(&self.ending),
                TERMINATED_TIMEOUT.as_secs()
            ));
            return None;
        }
        self.phase = Phase::Wait(until);
        Some(if poll {
            Step::Run(self.reached.describe(&[ids_filter(&self.ending)], until))
        } else {
            Step::Sleep(until.min(now.saturating_add(DESCRIBE_EVERY)))
        })
    }

    fn fail_wait(&mut self, why: &str) {
        self.failures.extend(
            mem::take(&mut self.ending)
                .into_iter()
                .map(|id| (id.sandbox(), why.to_owned())),
        );
    }
}

fn shown(ids: &BTreeSet<impl fmt::Display>) -> String {
    let shown: Vec<String> = ids.iter().map(|id| format!("`{id}`")).collect();
    shown.join(", ")
}
