//! Check each requested instance's owner before termination. Keep its hard-end
//! timer until EC2 positively confirms termination.

use std::collections::{BTreeSet, VecDeque};
use std::mem;
use std::time::Duration;

use provider::command::{Cause, Job, Output, Pending, Step};
use provider::{RunTag, SandboxId, Undeleted};
use serde::Deserialize;

use super::{
    CALLS, DESCRIBE_EVERY, InstanceId, LOCATE_TIMEOUT, Reached, State, described, ids_filter,
    timer_name, with_error_code,
};

// EC2 accepts at most 200 filter values per request.
// https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/Using_Filtering.html
const FILTER_VALUES: usize = 200;
const TERMINATED_TIMEOUT: Duration = Duration::from_mins(10);
type ResultOfDelete = Result<(), Undeleted>;

struct Delete<'a> {
    reached: &'a Reached,
    run: RunTag,
    phase: Phase,
    remaining: BTreeSet<InstanceId>,
    ending: BTreeSet<InstanceId>,
    timers: BTreeSet<InstanceId>,
    failures: Vec<(SandboxId, String)>,
}

enum Phase {
    Start(BTreeSet<InstanceId>),
    Describe(Poll),
    Terminate(InstanceId),
    Unset(InstanceId),
}

struct Poll {
    check: Check,
    by: Duration,
    pending: VecDeque<InstanceId>,
    retry: VecDeque<InstanceId>,
}

enum Check {
    Inspect,
    Missing,
    Termination,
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
            phase: Phase::Start(checking),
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
        match (
            mem::replace(&mut self.phase, Phase::Start(BTreeSet::new())),
            output,
        ) {
            (Phase::Start(ids), None) => {
                if !ids.is_empty() {
                    return self.describe(Poll::new(Check::Inspect, by, ids));
                }
            }
            (Phase::Describe(poll), result) => {
                if let Some(step) = self.poll(now, poll, result) {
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
                        "cannot confirm termination of instance `{id}`: {}. Check schedule `{}/{}`",
                        error.message,
                        self.reached.group.0,
                        timer_name(&self.run, &id)
                    ),
                )),
            },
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
            _ => unreachable!("only dispatched commands resume with a result"),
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
            let ids = mem::take(&mut self.ending);
            return self.describe(Poll::new(Check::Termination, until, ids));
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

impl Poll {
    fn new(check: Check, by: Duration, ids: BTreeSet<InstanceId>) -> Self {
        Self {
            check,
            by,
            pending: ids.into_iter().collect(),
            retry: VecDeque::new(),
        }
    }
}

impl Delete<'_> {
    fn describe(&mut self, poll: Poll) -> Step<ResultOfDelete> {
        let filter = ids_filter(poll.pending.iter().take(FILTER_VALUES));
        let command = self.reached.describe(&[filter], poll.by);
        self.phase = Phase::Describe(poll);
        Step::Run(command)
    }

    fn poll(
        &mut self,
        now: Duration,
        mut poll: Poll,
        output: Option<Output>,
    ) -> Option<Step<ResultOfDelete>> {
        if let Some(output) = output {
            self.classify(&mut poll, output);
        }
        let sleep = poll.pending.is_empty();
        if sleep {
            if poll.retry.is_empty() {
                return None;
            }
            mem::swap(&mut poll.pending, &mut poll.retry);
            if matches!(poll.check, Check::Inspect) {
                poll.check = Check::Missing;
                poll.by = now.saturating_add(LOCATE_TIMEOUT);
            }
        }
        if now >= poll.by {
            for id in poll.pending.into_iter().chain(poll.retry) {
                let why = match poll.check {
                    Check::Inspect | Check::Missing => format!(
                        "EC2 did not describe instance `{id}` before the lookup deadline. It may still run"
                    ),
                    Check::Termination => format!(
                        "EC2 did not confirm termination of `{id}` within {} s. It may still run",
                        TERMINATED_TIMEOUT.as_secs()
                    ),
                };
                self.failures.push((id.sandbox(), why));
            }
            return None;
        }
        if sleep {
            let wake = poll.by.min(now.saturating_add(DESCRIBE_EVERY));
            self.phase = Phase::Describe(poll);
            Some(Step::Sleep(wake))
        } else {
            Some(self.describe(poll))
        }
    }

    fn classify(&mut self, poll: &mut Poll, output: Output) {
        let count = poll.pending.len().min(FILTER_VALUES);
        let asked = poll.pending.drain(..count);
        let found = match described(output, &self.run) {
            Ok(found) => found,
            Err(why) => {
                let asked: Vec<_> = asked.collect();
                let ids: Vec<_> = asked.iter().map(|id| format!("`{id}`")).collect();
                let ids = ids.join(", ");
                let why = match poll.check {
                    Check::Inspect | Check::Missing => {
                        format!("looking up {ids} failed, so those instances were left: {why}")
                    }
                    Check::Termination => {
                        format!("waiting for {ids} to be terminated failed: {why}")
                    }
                };
                self.failures
                    .extend(asked.into_iter().map(|id| (id.sandbox(), why.clone())));
                return;
            }
        };
        for id in asked {
            let Some(item) = found.get(&id) else {
                poll.retry.push_back(id);
                continue;
            };
            match item.state {
                State::Terminated => {
                    self.timers.insert(id);
                }
                _ if matches!(poll.check, Check::Termination) => poll.retry.push_back(id),
                _ if !item.can_release() => self.failures.push((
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
}
