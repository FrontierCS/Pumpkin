use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;
use std::{fmt, process, thread};

use aws::Bound;
use ec2_boot::{Start, boot_lines};
use jiff::Timestamp;
use provider::{
    Admits, Console, Create, Created, Listed, Role, RunTag, SandboxId, Sweep, Undeleted, UnixTime,
};
use schema::ir::Name;
use serde::Deserialize;
use serde_json::{Value, json};
use stdx::{Context as _, Deadline};

use crate::iam::CALLS;
use crate::user_data::user_data;
use crate::{Ec2, InstanceClass, Reached};

pub(crate) const RUN_TAG: &str = "pumpkin:run";

const ROLE_TAG: &str = "pumpkin:role";

// EC2 describe is eventually consistent after `run-instances`.
const LISTED_TIMEOUT: Duration = Duration::from_secs(200);

// Upper bound for guest shutdown plus ENI/EBS teardown.
const TERMINATED_TIMEOUT: Duration = Duration::from_mins(10);

const DESCRIBE_EVERY: Duration = Duration::from_secs(5);

// EC2 accepts at most 200 filter values per request.
// https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/Using_Filtering.html
const FILTER_VALUES: usize = 200;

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
        let tags = tag_specifications(run, name, role_name);
        let id = self.launch(class, run, name, &tags, &user_data, by)?;
        self.set_timer(run, &id, hard_end, by)?;
        self.listed(run, &id, by)?;
        let admits = self.documents.clone().admits(id.0.clone());
        let created = Created {
            id: SandboxId::from(id.0),
            phases: Vec::new(),
        };
        Ok((created, admits))
    }

    fn launch(
        &self,
        class: &InstanceClass,
        run: &RunTag,
        name: &Name,
        tags: &str,
        user_data: &str,
        by: Deadline,
    ) -> Result<InstanceId, String> {
        // Pass user data via file to stay under OS argv limits; `+` never appears in run or name.
        let file = self.dir.join(format!(
            "pumpkin-user-data-{}-{}+{name}",
            process::id(),
            run.as_str()
        ));
        let uri = format!("file://{}", file.display());
        let launch_template = format!(
            "LaunchTemplateId={},Version={}",
            class.template.0, class.version
        );
        let args = [
            "--launch-template",
            &launch_template,
            // Poweroff from `ec2-boot` must terminate (not stop) the instance.
            "--instance-initiated-shutdown-behavior",
            "terminate",
            // IMDSv2 with hop limit 1 blocks containers behind the veth/bridge from IMDS.
            "--metadata-options",
            "HttpEndpoint=enabled,HttpTokens=required,HttpPutResponseHopLimit=1",
            "--tag-specifications",
            tags,
            "--user-data",
            &uri,
        ];
        let launched = write_private(&self.dir, &file, user_data).and_then(|()| {
            (self.reached.cli).json::<Launched>(&CALLS.launch, &args, Bound::By(by))
        });
        let _ = fs::remove_file(&file);
        let Launched {
            instances: [LaunchedInstance { instance_id }],
        } = launched?;
        Ok(instance_id)
    }

    fn set_timer(
        &self,
        run: &RunTag,
        id: &InstanceId,
        hard_end: HardEnd,
        by: Deadline,
    ) -> Result<(), String> {
        let (group, role_arn) = (&self.reached.group, &self.timer_role);
        let name = timer_name(run, id);
        let timer = Timestamp::UNIX_EPOCH.saturating_add(Duration::from_secs(hard_end.timer()));
        let at = timer
            .unwrap_or(Timestamp::MAX)
            .strftime("at(%Y-%m-%dT%H:%M:%S)")
            .to_string();
        let target = json!({
            "Arn": format!("arn:{}:scheduler:::aws-sdk:ec2:terminateInstances", role_arn.partition()),
            "RoleArn": role_arn.as_str(),
            "Input": json!({ "InstanceIds": [id.0] }).to_string(),
        });
        let target = target.to_string();
        let args = [
            "--group-name",
            &group.0,
            "--name",
            &name,
            "--schedule-expression",
            &at,
            "--schedule-expression-timezone",
            "UTC",
            "--flexible-time-window",
            "Mode=OFF",
            // Self-delete after firing so orphaned schedules from lost runs clean themselves up.
            "--action-after-completion",
            "DELETE",
            "--target",
            &target,
        ];
        let made = (self.reached.cli)
            .run(&CALLS.set_timer, &args, Bound::By(by))
            .map(drop);
        made.context(format_args!(
            "making instance `{id}`'s timer, schedule `{}/{name}`, failed",
            group.0
        ))
    }

    // Wait until describe sees the instance so `Sweep::list` never mistakes a new launch for ended.
    fn listed(&self, run: &RunTag, id: &InstanceId, by: Deadline) -> Result<(), String> {
        let listing = Deadline::after(LISTED_TIMEOUT);
        let filters = [run_filter(run), ids_filter([id])];
        loop {
            if !(self.reached.described(&filters, Bound::By(by))?).is_empty() {
                return Ok(());
            }
            let Some(left) = listing.remaining() else {
                return Err(format!(
                    "run `{}`'s list didn't find instance `{id}` within {} s of its launch: \
                     expected EC2 to list it by then",
                    run.as_str(),
                    LISTED_TIMEOUT.as_secs()
                ));
            };
            let before_by = by.remaining().unwrap_or(Duration::ZERO);
            thread::sleep(left.min(before_by).min(DESCRIBE_EVERY));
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
        let found = (self.reached).described(&[ids_filter([&id])], Bound::Call)?;
        if !(found.iter()).any(|found| found.instance_id == id && found.is_of(run)) {
            return Err(not_ours());
        }
        let read = ["--instance-id", &id.0, "--latest"];
        let ConsoleOutput { output } =
            (self.reached.cli).json(&CALLS.console, &read, Bound::Call)?;
        let output = output.unwrap_or_default();
        let text: String = boot_lines(&output).flat_map(|line| [line, "\n"]).collect();
        Ok(Console { text })
    }
}

impl Sweep for Reached {
    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        let found = self.described(&[run_filter(run)], Bound::Call)?;
        let listed = found.into_iter().filter_map(|found| {
            let ListedInstance {
                instance_id,
                state: InstanceState { name },
                tags: _,
            } = found;
            // `ec2-boot` runs once, so stopping or stopped instances never serve again.
            let ended = match name {
                State::Pending | State::Running => false,
                State::ShuttingDown | State::Stopping | State::Stopped => true,
                State::Terminated => return None,
            };
            let id = SandboxId::from(instance_id.0);
            Some(Listed { id, ended })
        });
        Ok(listed.collect())
    }

    /// Bounds each `aws` command that looks up owners, terminates an instance or deletes a timer
    /// by a [`Bound::Call`] of its own, so a throttled command can't use up the time of the ones
    /// after it. Bounds the wait for the terminations by `TERMINATED_TIMEOUT` in all. So deleting
    /// n instances takes at most (2n + ⌈n / `FILTER_VALUES`⌉) × [`Bound::Call`] +
    /// `TERMINATED_TIMEOUT`.
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        let asked = ids
            .iter()
            .map(|id| InstanceId::try_from(id.as_str().to_owned()));
        let asked: BTreeSet<InstanceId> = asked.filter_map(Result::ok).collect();
        let asked: Vec<&InstanceId> = asked.iter().collect();
        let mut failures = Vec::new();
        // Describe by ID alone so another run's instance is detected and rejected by tag check.
        let found = self.described_each(Lookup::Owners, &asked, &mut failures);
        // Only delete timers for instances confirmed terminated or expired from EC2 describe.
        let mut ended = BTreeSet::new();
        let (mut ending, mut unterminated) = (BTreeSet::new(), Vec::new());
        for (id, found) in found {
            let Some(found) = found else {
                ended.insert(id);
                continue;
            };
            match found.state.name {
                // Check before tags because EC2 drops tags from terminated instances after a delay.
                State::Terminated => {
                    ended.insert(id);
                }
                _ if !found.is_of(run) => failures.push((
                    id.sandbox(),
                    format!(
                        "instance `{id}` is no sandbox of run `{}`, so it was left: name only the \
                         run's own, which its list finds",
                        run.as_str()
                    ),
                )),
                State::ShuttingDown => {
                    ending.insert(id);
                }
                State::Pending | State::Running | State::Stopping | State::Stopped => {
                    unterminated.push(id);
                }
            }
        }
        // Terminate individually because batch `terminate-instances` is all-or-nothing.
        for id in unterminated {
            match self.terminate(id, Bound::Call) {
                Ok(()) => {
                    ending.insert(id);
                }
                Err(left) => failures.push((id.sandbox(), left)),
            }
        }
        ended.extend(self.terminated(ending, &mut failures));
        let untimed = ended.into_iter().map(|id| {
            let unset = self.unset_timer(run, id);
            unset.map_err(|why| (id.sandbox(), why))
        });
        failures.extend(untimed.filter_map(Result::err));
        Undeleted::of(failures)
    }
}

impl Reached {
    fn unset_timer(&self, run: &RunTag, id: &InstanceId) -> Result<(), String> {
        let group = &self.group.0;
        let name = timer_name(run, id);
        let args = ["--group-name", group, "--name", &name];
        (self
            .cli
            .run_found(&CALLS.unset_timer, &args, Bound::Call)
            .map(drop))
        .context(format_args!(
            "deleting terminated instance `{id}`'s timer, schedule `{group}/{name}`, failed"
        ))
    }

    /// Waits until EC2 describes each of `ids` as terminated, or no longer describes it, and
    /// returns those it did. Each other ID goes to `failures`, with why.
    fn terminated<'i>(
        &self,
        ids: BTreeSet<&'i InstanceId>,
        failures: &mut Vec<(SandboxId, String)>,
    ) -> Vec<&'i InstanceId> {
        let by = Deadline::after(TERMINATED_TIMEOUT);
        let mut ended = Vec::new();
        let mut waiting: Vec<&InstanceId> = ids.into_iter().collect();
        while !waiting.is_empty() {
            let found = self.described_each(Lookup::Termination(by), &waiting, failures);
            waiting.clear();
            for (id, found) in found {
                if found.is_none_or(|found| matches!(found.state.name, State::Terminated)) {
                    ended.push(id);
                } else {
                    waiting.push(id);
                }
            }
            // Once `by` has passed, the next lookup fails each instance still waiting.
            if !waiting.is_empty()
                && let Some(left) = by.remaining()
            {
                thread::sleep(left.min(DESCRIBE_EVERY));
            }
        }
        ended
    }

    /// Describes `ids` by ID, in batches that EC2 accepts, and returns each ID of a batch that
    /// EC2 described, with its instance unless EC2 found none. Each other ID goes to `failures`,
    /// with why: those of a batch that failed, and for a wait, those it had no time left to send.
    fn described_each<'i>(
        &self,
        lookup: Lookup,
        ids: &[&'i InstanceId],
        failures: &mut Vec<(SandboxId, String)>,
    ) -> Vec<(&'i InstanceId, Option<ListedInstance>)> {
        let mut found = Vec::new();
        for batch in ids.chunks(FILTER_VALUES) {
            let bound = match lookup {
                Lookup::Owners => Bound::Call,
                Lookup::Termination(by) if by.remaining().is_some() => Bound::By(by),
                Lookup::Termination(_) => {
                    let why = wait_expired(batch);
                    failures.extend(batch.iter().map(|id| (id.sandbox(), why.clone())));
                    continue;
                }
            };
            let filter = ids_filter(batch.iter().copied());
            let listed = match self.described(&[filter], bound) {
                Ok(listed) => listed,
                Err(why) => {
                    let why = lookup.failed(batch, &why);
                    failures.extend(batch.iter().map(|id| (id.sandbox(), why.clone())));
                    continue;
                }
            };
            let mut listed: BTreeMap<String, ListedInstance> = (listed.into_iter())
                .map(|found| (found.instance_id.0.clone(), found))
                .collect();
            found.extend(batch.iter().map(|&id| (id, listed.remove(id.0.as_str()))));
        }
        found
    }

    fn described(&self, filters: &[String], bound: Bound) -> Result<Vec<ListedInstance>, String> {
        let mut args = vec!["--filters"];
        args.extend(filters.iter().map(String::as_str));
        let Reservations { reservations } = self.cli.json(&CALLS.describe, &args, bound)?;
        let instances = reservations.into_iter().flat_map(|found| found.instances);
        Ok(instances.collect())
    }

    fn terminate(&self, id: &InstanceId, bound: Bound) -> Result<(), String> {
        let terminate = ["--instance-ids", &id.0];
        (self.cli.run(&CALLS.terminate, &terminate, bound).map(drop)).context(format_args!(
            "instance `{id}` is left, as terminating it failed"
        ))
    }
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

fn run_filter(run: &RunTag) -> String {
    format!("Name=tag:{RUN_TAG},Values={}", run.as_str())
}

// Unlike `--instance-ids`, a filter ignores unknown IDs instead of failing.
fn ids_filter<'a>(ids: impl IntoIterator<Item = &'a InstanceId>) -> String {
    let ids: Vec<&str> = ids.into_iter().map(|id| id.0.as_str()).collect();
    format!("Name=instance-id,Values={}", ids.join(","))
}

fn shown(ids: &[&InstanceId]) -> String {
    let shown: Vec<String> = ids.iter().map(|id| format!("`{id}`")).collect();
    shown.join(", ")
}

fn wait_expired(ids: &[&InstanceId]) -> String {
    format!(
        "EC2 didn't describe {} as terminated within {} s of the delete's terminations: expected \
         it to end each by then, and each may still run",
        shown(ids),
        TERMINATED_TIMEOUT.as_secs()
    )
}

/// Why a delete describes instances, which bounds each batch's call and names its failure.
#[derive(Clone, Copy)]
enum Lookup {
    /// To check their owners, each batch's call killed at its own [`Bound::Call`].
    Owners,
    /// To wait for their termination, each batch's call killed at the wait's deadline.
    Termination(Deadline),
}

impl Lookup {
    fn failed(self, ids: &[&InstanceId], why: &str) -> String {
        let ids = shown(ids);
        match self {
            Self::Owners => format!("looking up {ids} failed, so those instances were left: {why}"),
            Self::Termination(_) => format!("waiting for {ids} to be terminated failed: {why}"),
        }
    }
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(try_from = "String")]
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

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Launched {
    instances: [LaunchedInstance; 1],
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LaunchedInstance {
    instance_id: InstanceId,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reservations {
    reservations: Vec<Reservation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reservation {
    instances: Vec<ListedInstance>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ListedInstance {
    instance_id: InstanceId,
    state: InstanceState,
    #[serde(default)]
    tags: Vec<Tag>,
}

impl ListedInstance {
    fn is_of(&self, run: &RunTag) -> bool {
        (self.tags.iter()).any(|Tag { key, value }| key == RUN_TAG && value == run.as_str())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Tag {
    key: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InstanceState {
    name: State,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Pending,
    Running,
    ShuttingDown,
    Terminated,
    Stopping,
    Stopped,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConsoleOutput {
    output: Option<String>,
}

fn tag_specifications(run: &RunTag, name: &Name, role: &Name) -> String {
    let named = format!("{}.{name}", run.as_str());
    let tags = [
        (RUN_TAG, run.as_str()),
        (ROLE_TAG, role.as_str()),
        ("Name", &named),
    ];
    let tags: Vec<Value> = (tags.iter())
        .map(|(key, value)| json!({ "Key": key, "Value": value }))
        .collect();
    let specifications = json!([
        { "ResourceType": "instance", "Tags": tags },
        { "ResourceType": "volume", "Tags": tags },
    ]);
    specifications.to_string()
}

fn write_private(dir: &Path, path: &Path, text: &str) -> Result<(), String> {
    let opened = fs::create_dir_all(dir)
        .and_then(|()| (OpenOptions::new().write(true).create_new(true).mode(0o600)).open(path));
    let written = opened.and_then(|mut file| file.write_all(text.as_bytes()));
    written.map_err(|error| {
        format!(
            "the user data's file {} can't be written: {error}: expected its directory to take a \
             new file of this user's",
            path.display()
        )
    })
}
