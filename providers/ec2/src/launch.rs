use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;
use std::{fmt, thread};

use aws::Bound;
use aws::ec2::{Filter, Instance, InstanceState, RunInstances, Tag, TagSpecification};
use aws::scheduler::{CreateSchedule, DeleteOutcome};
use ec2_boot::{Start, boot_lines};
use jiff::Timestamp;
use provider::{
    Admits, Console, Create, Created, Listed, Role, RunTag, SandboxId, Sweep, Undeleted, UnixTime,
};
use ring::rand::{SecureRandom as _, SystemRandom};
use schema::ir::Name;
use serde_json::json;
use stdx::{Context as _, Deadline};

use crate::iam::CALLS;
use crate::user_data::user_data;
use crate::{Ec2, InstanceClass, Reached};

pub(crate) const RUN_TAG: &str = "pumpkin:run";

const ROLE_TAG: &str = "pumpkin:role";

// EC2 limits `Filter` value lists to 200 entries; chunk both describe and terminate at 200.
const EC2_BATCH_LIMIT: usize = 200;

// EC2 describe is eventually consistent after `RunInstances`.
pub(crate) const LISTED_TIMEOUT: Duration = Duration::from_secs(200);

// Upper bound for guest shutdown plus ENI/EBS teardown.
pub(crate) const TERMINATED_TIMEOUT: Duration = Duration::from_mins(10);

pub(crate) const DESCRIBE_EVERY: Duration = Duration::from_secs(5);

const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(30);

const TERMINATE_FALLBACK_TIMEOUT: Duration = Duration::from_mins(10);

impl Ec2<'_> {
    /// Launches an instance, sets its hard-end timer, and waits until EC2 lists it.
    pub(crate) fn create_instance(
        &self,
        create: &Create,
        gateway: SocketAddr,
    ) -> Result<(Created, Admits), String> {
        let Create {
            run,
            name,
            role,
            instance: _,
            class,
            image,
            assets: _,
            sandboxd,
            ops,
            model,
            hard_end,
            by,
        } = create;
        let SocketAddr::V4(gateway) = gateway else {
            return Err(format!(
                "an EC2 sandbox's container dials the gateway at an IPv4 address on the \
                 envelope's network: expected one, not {gateway}"
            ));
        };
        let Role {
            name: role_name,
            user,
            resources,
            instances: _,
            companions: _,
        } = role;
        let class = (self.classes.get(class))
            .ok_or_else(|| format!("class `{class}` is none of the envelope's"))?;
        let hard_end = HardEnd::of(*hard_end);
        let start = Start {
            hard_end_unix_seconds: hard_end.0,
            pulls_by_unix_seconds: by.since_epoch().as_secs(),
            role_image: image.as_str().to_owned(),
            sandboxd_image: sandboxd.as_str().to_owned(),
            user: *user,
            resources: *resources,
            credential_helper: self
                .registry
                .credential_helper()
                .map(|helper| helper.as_str().to_owned()),
            gateway,
            ops: *ops,
            model: *model,
        };
        let by = Deadline::at_unix(by.since_epoch());
        let user_data = user_data(&start)?;
        let id = self.launch(class, run, name, role_name, &user_data, by)?;
        if let Err(why) = self.set_timer(run, &id, hard_end, by) {
            return Err(self.rollback_instance(&id, why));
        }
        if let Err(why) = self.listed(run, &id, by) {
            // Never disarm an already-created hard-end timer during rollback;
            // `ActionAfterCompletion` and `Sweep::delete` clean it up once terminated.
            return Err(self.rollback_instance(&id, why));
        }
        let admits = self.documents.clone().admits(id.0.clone());
        let created = Created {
            id: SandboxId::from(id.0),
            phases: Vec::new(),
        };
        Ok((created, admits))
    }

    fn rollback_instance(&self, id: &InstanceId, mut why: String) -> String {
        // Never treat `InvalidInstanceID.NotFound` as success right after `RunInstances`, because
        // EC2 is eventually consistent and the newly launched instance may still be booting.
        if let Err(rb_err) = self
            .reached
            .terminate_one(id, Bound::By(Deadline::after(ROLLBACK_TIMEOUT)))
        {
            let _ = write!(why, "; rolling back instance {id} also failed: {rb_err}");
        }
        why
    }

    fn launch(
        &self,
        class: &InstanceClass,
        run: &RunTag,
        name: &Name,
        role: &Name,
        user_data: &str,
        by: Deadline,
    ) -> Result<InstanceId, String> {
        let client_token = random_client_token()?;
        let named = format!("{}.{name}", run.as_str());
        let tags = [
            (RUN_TAG, run.as_str()),
            (ROLE_TAG, role.as_str()),
            ("Name", named.as_str()),
        ];
        let tag_specifications = [
            TagSpecification {
                resource_type: "instance",
                tags: &tags,
            },
            TagSpecification {
                resource_type: "volume",
                tags: &tags,
            },
        ];
        let req = RunInstances {
            launch_template_id: &class.template.0,
            launch_template_version: class.version.get(),
            user_data,
            client_token: &client_token,
            tag_specifications: &tag_specifications,
        };
        let id = self
            .reached
            .client
            .ec2_run_instances(&CALLS.launch, &req, Bound::By(by))
            .map_err(|error| error.to_string())?;
        InstanceId::try_from(id)
    }

    fn set_timer(
        &self,
        run: &RunTag,
        id: &InstanceId,
        hard_end: HardEnd,
        by: Deadline,
    ) -> Result<(), String> {
        let client_token = random_client_token()?;
        let (group, role_arn) = (&self.reached.group, &self.timer_role);
        let name = timer_name(run, id);
        let timer = Timestamp::UNIX_EPOCH.saturating_add(Duration::from_secs(hard_end.timer()));
        let at = timer
            .unwrap_or(Timestamp::MAX)
            .strftime("at(%Y-%m-%dT%H:%M:%S)")
            .to_string();
        let target_arn = format!(
            "arn:{}:scheduler:::aws-sdk:ec2:terminateInstances",
            role_arn.partition()
        );
        let target_input = json!({ "InstanceIds": [id.0] }).to_string();
        let req = CreateSchedule {
            group: &group.0,
            name: &name,
            schedule_expression: &at,
            timezone: "UTC",
            target_arn: &target_arn,
            target_role_arn: role_arn.as_str(),
            target_input: &target_input,
            client_token: &client_token,
        };
        self.reached
            .client
            .scheduler_create_schedule(&CALLS.set_timer, &req, Bound::By(by))
            .context(format_args!(
                "making instance `{id}`'s timer, schedule `{}/{name}`, failed",
                group.0
            ))
    }

    // Wait until describe sees the instance so `Sweep::list` never mistakes a new launch for ended.
    fn listed(&self, run: &RunTag, id: &InstanceId, by: Deadline) -> Result<(), String> {
        let listing = Deadline::after(self.listed_timeout);
        let run_values = [run.as_str()];
        let id_values = [id.0.as_str()];
        let filters = [
            Filter {
                name: "tag:pumpkin:run",
                values: &run_values,
            },
            Filter {
                name: "instance-id",
                values: &id_values,
            },
        ];
        loop {
            if !(self.reached.described(&filters, Bound::By(by))?).is_empty() {
                return Ok(());
            }
            let Some(left) = listing.remaining() else {
                return Err(format!(
                    "run `{}`'s list didn't find instance `{id}` within {} s of its launch: \
                     expected EC2 to list it by then",
                    run.as_str(),
                    self.listed_timeout.as_secs()
                ));
            };
            let before_by = by.remaining().unwrap_or(Duration::ZERO);
            if !self.reached.describe_every.is_zero() {
                thread::sleep(left.min(before_by).min(self.reached.describe_every));
            }
        }
    }

    pub(crate) fn read_console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        let not_ours = || {
            format!(
                "`{}` is no sandbox of run `{}`: name one that the run's list finds",
                id.as_str().escape_debug(),
                run.as_str()
            )
        };
        let Ok(id) = InstanceId::try_from(id.as_str().to_owned()) else {
            return Err(not_ours());
        };
        // Describe by ID so recently terminated instances are still readable, then verify run tag.
        let id_values = [id.0.as_str()];
        let filters = [Filter {
            name: "instance-id",
            values: &id_values,
        }];
        let found = self.reached.described(&filters, Bound::Call)?;
        if !(found.iter()).any(|found| found.instance_id == id.0 && is_of(found, run)) {
            return Err(not_ours());
        }
        let output = self
            .reached
            .client
            .ec2_get_console_output(&CALLS.console, &id.0, Bound::Call)
            .map_err(|error| error.to_string())?;
        let text = boot_lines(&output).flat_map(|line| [line, "\n"]).collect();
        Ok(Console { text })
    }
}

impl Sweep for Reached {
    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        let run_values = [run.as_str()];
        let filters = [Filter {
            name: "tag:pumpkin:run",
            values: &run_values,
        }];
        let found = self.described(&filters, Bound::Call)?;
        let mut listed = Vec::with_capacity(found.len());
        for instance in found {
            let id = InstanceId::try_from(instance.instance_id)?;
            // `ec2-boot` runs once, so stopping or stopped instances never serve again.
            let ended = match instance.state {
                InstanceState::Pending | InstanceState::Running => false,
                InstanceState::ShuttingDown | InstanceState::Stopping | InstanceState::Stopped => {
                    true
                }
                InstanceState::Terminated => continue,
            };
            listed.push(Listed {
                id: SandboxId::from(id.0),
                ended,
            });
        }
        Ok(listed)
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        let asked: Vec<InstanceId> = ids
            .iter()
            .filter_map(|id| InstanceId::try_from(id.as_str().to_owned()).ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if asked.is_empty() {
            return Ok(());
        }
        let mut state = DeleteState::default();
        self.describe_for_delete(run, &asked, &mut state);
        self.terminate_batches(&mut state);
        match self.terminated(state.ending.clone()) {
            Ok(()) => state.ended.extend(state.ending),
            Err((left, why)) => {
                state
                    .failures
                    .extend(left.iter().map(|id| (id.sandbox(), why.clone())));
                state.ended.extend(state.ending.difference(&left).copied());
            }
        }
        for id in state.ended {
            if let Err(why) = self.unset_timer(run, id) {
                state.failures.push((id.sandbox(), why));
            }
        }
        Undeleted::of(state.failures)
    }
}

#[derive(Default)]
struct DeleteState<'a> {
    ended: BTreeSet<&'a InstanceId>,
    ending: BTreeSet<&'a InstanceId>,
    to_terminate: Vec<&'a InstanceId>,
    failures: Vec<(SandboxId, String)>,
}

impl Reached {
    fn describe_for_delete<'a>(
        &self,
        run: &RunTag,
        asked: &'a [InstanceId],
        state: &mut DeleteState<'a>,
    ) {
        for chunk in asked.chunks(EC2_BATCH_LIMIT) {
            let id_strs: Vec<&str> = chunk.iter().map(|id| id.0.as_str()).collect();
            let filters = [Filter {
                name: "instance-id",
                values: &id_strs,
            }];
            let unfound = format_args!(
                "looking up {} failed, so no instance was terminated",
                shown_slice(chunk)
            );
            // Describe by ID alone so another run's instance is detected and rejected by tag check.
            let found = match self.described(&filters, Bound::Call).context(unfound) {
                Ok(found) => found,
                Err(why) => {
                    for id in chunk {
                        state.failures.push((id.sandbox(), why.clone()));
                    }
                    continue;
                }
            };
            // Classify absent IDs as ended ONLY within this succeeded chunk.
            for id in chunk {
                if !found.iter().any(|inst| inst.instance_id == id.0) {
                    state.ended.insert(id);
                }
            }
            for inst in &found {
                let Some(id) = chunk.iter().find(|id| id.0 == inst.instance_id) else {
                    continue;
                };
                match inst.state {
                    // Check before tags because EC2 drops tags from terminated instances later.
                    InstanceState::Terminated => {
                        state.ended.insert(id);
                    }
                    _ if !is_of(inst, run) => state.failures.push((
                        id.sandbox(),
                        format!(
                            "instance `{id}` is no sandbox of run `{}`, so it was left: name only \
                             the run's own, which its list finds",
                            run.as_str()
                        ),
                    )),
                    InstanceState::ShuttingDown => {
                        state.ending.insert(id);
                    }
                    InstanceState::Pending
                    | InstanceState::Running
                    | InstanceState::Stopping
                    | InstanceState::Stopped => state.to_terminate.push(id),
                }
            }
        }
    }

    fn terminate_batches(&self, state: &mut DeleteState<'_>) {
        let to_terminate = std::mem::take(&mut state.to_terminate);
        for chunk in to_terminate.chunks(EC2_BATCH_LIMIT) {
            let batch_ids: Vec<&str> = chunk.iter().map(|id| id.0.as_str()).collect();
            match self
                .client
                .ec2_terminate_instances(&CALLS.terminate, &batch_ids, Bound::Call)
            {
                Ok(()) => state.ending.extend(chunk.iter().copied()),
                Err(err) if chunk.len() == 1 => {
                    let id = chunk[0];
                    if err.is_code("InvalidInstanceID.NotFound") {
                        state.ended.insert(id);
                    } else {
                        state.failures.push((
                            id.sandbox(),
                            format!("instance `{id}` is left, as terminating it failed: {err}"),
                        ));
                    }
                }
                Err(err) if err.is_isolatable_client_error() => {
                    self.terminate_chunk_fallback(chunk, state);
                }
                Err(err) => {
                    for &id in chunk {
                        state.failures.push((
                            id.sandbox(),
                            format!("instance `{id}` is left, as terminating it failed: {err}"),
                        ));
                    }
                }
            }
        }
    }

    fn terminate_chunk_fallback<'a>(&self, chunk: &[&'a InstanceId], state: &mut DeleteState<'a>) {
        let by = Deadline::after(TERMINATE_FALLBACK_TIMEOUT);
        for &id in chunk {
            match self.client.ec2_terminate_instances(
                &CALLS.terminate,
                &[id.0.as_str()],
                Bound::By(by),
            ) {
                Ok(()) => {
                    state.ending.insert(id);
                }
                Err(err) if err.is_code("InvalidInstanceID.NotFound") => {
                    state.ended.insert(id);
                }
                Err(err) => state.failures.push((
                    id.sandbox(),
                    format!("instance `{id}` is left, as terminating it failed: {err}"),
                )),
            }
        }
    }

    fn unset_timer(&self, run: &RunTag, id: &InstanceId) -> Result<(), String> {
        let group = &self.group.0;
        let name = timer_name(run, id);
        self.client
            .scheduler_delete_schedule(&CALLS.unset_timer, group, &name, Bound::Call)
            .map(|outcome| match outcome {
                DeleteOutcome::Deleted | DeleteOutcome::NotFound => (),
            })
            .context(format_args!(
                "deleting terminated instance `{id}`'s timer, schedule `{group}/{name}`, failed"
            ))
    }

    fn terminated<'i>(
        &self,
        mut ids: BTreeSet<&'i InstanceId>,
    ) -> Result<(), (BTreeSet<&'i InstanceId>, String)> {
        let by = Deadline::after(self.terminated_timeout);
        while !ids.is_empty() {
            let snapshot: Vec<&'i InstanceId> = ids.iter().copied().collect();
            for chunk in snapshot.chunks(EC2_BATCH_LIMIT) {
                let id_strs: Vec<&str> = chunk.iter().map(|id| id.0.as_str()).collect();
                let filters = [Filter {
                    name: "instance-id",
                    values: &id_strs,
                }];
                let waiting = format_args!("waiting for {} to be terminated failed", shown(&ids));
                let found = match self.described(&filters, Bound::By(by)).context(waiting) {
                    Ok(found) => found,
                    Err(why) => return Err((ids, why)),
                };
                let unterminated: BTreeSet<&str> = found
                    .iter()
                    .filter(|inst| !matches!(inst.state, InstanceState::Terminated))
                    .map(|inst| inst.instance_id.as_str())
                    .collect();
                // Remove terminated or expired IDs ONLY within this succeeded chunk.
                for id in chunk {
                    if !unterminated.contains(id.0.as_str()) {
                        ids.remove(id);
                    }
                }
            }
            if ids.is_empty() {
                break;
            }
            let Some(left) = by.remaining() else {
                let why = format!(
                    "EC2 didn't describe {} as terminated within {} s of the delete's \
                     terminations: expected it to end each by then, and each may still run",
                    shown(&ids),
                    self.terminated_timeout.as_secs()
                );
                return Err((ids, why));
            };
            if !self.describe_every.is_zero() {
                thread::sleep(left.min(self.describe_every));
            }
        }
        Ok(())
    }

    fn described(&self, filters: &[Filter<'_>], bound: Bound) -> Result<Vec<Instance>, String> {
        self.client
            .ec2_describe_instances(&CALLS.describe, filters, bound)
            .map_err(|error| error.to_string())
    }

    fn terminate_one(&self, id: &InstanceId, bound: Bound) -> Result<(), String> {
        self.client
            .ec2_terminate_instances(&CALLS.terminate, &[id.0.as_str()], bound)
            .context(format_args!(
                "instance `{id}` is left, as terminating it failed"
            ))
    }
}

fn is_of(instance: &Instance, run: &RunTag) -> bool {
    instance
        .tags
        .iter()
        .any(|Tag { key, value }| key == RUN_TAG && value == run.as_str())
}

fn random_client_token() -> Result<String, String> {
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "system randomness unavailable for AWS ClientToken".to_owned())?;
    let mut token = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

fn timer_name(run: &RunTag, id: &InstanceId) -> String {
    format!("{}.{id}", run.as_str())
}

#[derive(Clone, Copy)]
struct HardEnd(u64);

impl HardEnd {
    fn of(hard_end: UnixTime) -> Self {
        Self(hard_end.since_epoch().as_secs())
    }

    // Round up to the minute: EventBridge Scheduler fires within the target minute, so this runs
    // after `ec2-boot`'s own timer.
    fn timer(self) -> u64 {
        self.0.div_ceil(60) * 60
    }
}

fn shown(ids: &BTreeSet<impl fmt::Display>) -> String {
    let shown: Vec<String> = ids.iter().map(|id| format!("`{id}`")).collect();
    shown.join(", ")
}

fn shown_slice(ids: &[InstanceId]) -> String {
    let shown: Vec<String> = ids.iter().map(|id| format!("`{id}`")).collect();
    shown.join(", ")
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct InstanceId(String);

impl TryFrom<String> for InstanceId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        let digits = id
            .strip_prefix("i-")
            .filter(|digits| matches!(digits.len(), 8 | 17));
        if !digits.is_some_and(|digits| digits.bytes().all(hex)) {
            return Err(format!(
                "`{}` is not an instance's ID: use one such as `i-0123456789abcdef0`",
                id.escape_debug()
            ));
        }
        Ok(Self(id))
    }
}

impl InstanceId {
    fn sandbox(&self) -> SandboxId {
        SandboxId::from(self.0.clone())
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
