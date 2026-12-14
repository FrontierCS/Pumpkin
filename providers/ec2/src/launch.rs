//! EC2 sandbox lifecycle commands and their responses. The driver owns the clock and child I/O.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use aws::iam::Call;
use ec2_boot::{Start, boot_lines};
use jiff::Timestamp;
use provider::command::{self, Cause, Command, Failure, Job, Output, Pending, Service, Step};
use provider::operation::Time;
use provider::{Admits, Console, Create, Created, Listed, RunTag, SandboxId, Undeleted, UnixTime};
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::PrivateDial;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use stdx::Context as _;

use crate::iam::CALLS;
use crate::user_data::user_data;
use crate::{Instances, Reached};

mod delete;

pub(crate) const RUN_TAG: &str = "pumpkin:run";
const ROLE_TAG: &str = "pumpkin:role";

const LISTED_TIMEOUT: Duration = Duration::from_secs(200);
const LOCATE_TIMEOUT: Duration = Duration::from_secs(30);
const DESCRIBE_EVERY: Duration = Duration::from_secs(5);

type Started = Result<(Created, Admits), String>;

impl Service<PrivateDial, (Created, Admits)> for Instances {
    fn operations(&self) -> &dyn command::Operations {
        &self.reached
    }

    fn start(
        &self,
        create: &Create,
        dial: PrivateDial,
        time: Time,
    ) -> Result<Pending<'_, Started>, String> {
        let SocketAddr::V4(gateway) = dial.gateway else {
            return Err(format!(
                "an EC2 sandbox's container dials the gateway at an IPv4 address on the \
                 envelope's network: expected one, not {}",
                dial.gateway
            ));
        };
        let class = self
            .classes
            .get(&create.class)
            .ok_or_else(|| format!("class `{}` is none of the envelope's", create.class))?;
        let hard_end = HardEnd::of(create.hard_end);
        let start = Start {
            hard_end_unix_seconds: hard_end.0,
            pulls_by_unix_seconds: create.by.since_epoch().as_secs(),
            role_image: create.image.as_str().to_owned(),
            sandboxd_image: create.sandboxd.as_str().to_owned(),
            user: create.role.user,
            resources: create.role.resources,
            credential_helper: self.credential_helper.clone(),
            gateway,
            ops: create.ops,
            model: create.model,
        };
        let by = time.create_by(create);
        // The CLI receives this as a single argument. Keep secrets out of the
        // boot data and enforce EC2's raw size limit before dispatch.
        let input = user_data(&start)?;
        if input.len() > 16 * 1024 {
            return Err(format!(
                "EC2 user data is {} bytes, over the 16 KiB limit",
                input.len()
            ));
        }
        let tags = tag_specifications(&create.run, &create.name, &create.role.name);
        let token = client_token(&create.run, &create.name);
        let launch_template = format!(
            "LaunchTemplateId={},Version={}",
            class.template.0, class.version
        );
        let args = [
            "--launch-template",
            &launch_template,
            "--client-token",
            token.hex(),
            // Poweroff from `ec2-boot` must terminate (not stop) the instance.
            "--instance-initiated-shutdown-behavior",
            "terminate",
            // IMDSv2 with hop limit 1 blocks containers behind the veth/bridge from IMDS.
            "--metadata-options",
            "HttpEndpoint=enabled,HttpTokens=required,HttpPutResponseHopLimit=1",
            "--tag-specifications",
            &tags,
            "--user-data",
            &input,
        ];
        let command = with_error_code(self.reached.command(&CALLS.launch, &args, by));
        Ok(Box::new(Launch {
            instances: self,
            run: create.run.clone(),
            hard_end,
            by,
            phase: Phase::Launch(command),
        }))
    }
}

impl command::Operations for Reached {
    fn locate(&self, run: &RunTag, name: &Name) -> Pending<'_, Result<SandboxId, String>> {
        Box::new(Locate {
            reached: self,
            run: run.clone(),
            token: client_token(run, name),
            until: None,
            pause: DESCRIBE_EVERY,
        })
    }

    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &Value,
    ) -> Result<Pending<'_, Result<(), String>>, String> {
        if !token.is_null() {
            return Err("unrecognized pending EC2 launch".into());
        }
        Ok(Box::new(Confirm {
            reached: self,
            run: run.clone(),
            id: InstanceId::try_from(id.as_str().to_owned())?,
        }))
    }

    fn list(&self, run: &RunTag) -> Pending<'_, Result<Vec<Listed>, String>> {
        Box::new(List {
            reached: self,
            run: run.clone(),
        })
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Pending<'_, Result<(), Undeleted>> {
        self.deleting(run, ids)
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Pending<'_, Result<Console, String>> {
        Box::new(ReadConsole {
            reached: self,
            run: run.clone(),
            id: id.clone(),
            phase: ConsolePhase::Verify,
        })
    }
}

struct Launch<'a> {
    instances: &'a Instances,
    run: RunTag,
    hard_end: HardEnd,
    by: Duration,
    phase: Phase,
}

enum Phase {
    Launch(Command),
    Launched,
    Schedule(InstanceId),
    Scheduled(InstanceId),
    Listing { id: InstanceId, until: Duration },
    Finished,
}

impl Job<Started> for Launch<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Started> {
        self.advance(now, output)
            .unwrap_or_else(|why| Step::Done(Err(why)))
    }
}

impl Launch<'_> {
    fn advance(&mut self, now: Duration, output: Option<Output>) -> Result<Step<Started>, String> {
        let reached = &self.instances.reached;
        let (id, until) = match std::mem::replace(&mut self.phase, Phase::Finished) {
            Phase::Launch(command) => {
                self.phase = Phase::Launched;
                return Ok(Step::Run(command));
            }
            Phase::Launched => {
                let instance_id = launched(output.ok_or("missing launch result")?)?;
                let claim = instance_id.sandbox();
                self.phase = Phase::Schedule(instance_id);
                return Ok(Step::Claim(command::Allocation::Pending(
                    claim,
                    Value::Null,
                )));
            }
            Phase::Schedule(id) => {
                let timer = self.instances.timer(&self.run, &id, self.hard_end, self.by);
                self.phase = Phase::Scheduled(id);
                return Ok(Step::Run(timer));
            }
            Phase::Scheduled(id) => {
                output
                    .ok_or("missing timer result")?
                    .map_err(|e| e.message)
                    .context(format_args!(
                        "making instance `{id}`'s timer, schedule `{}/{}`, failed",
                        reached.group.0,
                        timer_name(&self.run, &id)
                    ))?;
                (id, self.by.min(now.saturating_add(LISTED_TIMEOUT)))
            }
            Phase::Listing { id, until } => {
                if let Some(result) = output {
                    if owned(result, &self.run, &id)? {
                        let created = Created {
                            id: id.sandbox(),
                            phases: Vec::new(),
                        };
                        let admits = self.instances.documents.clone().admits(id.0);
                        return Ok(Step::Done(Ok((created, admits))));
                    }
                    if now < until {
                        self.phase = Phase::Listing { id, until };
                        return Ok(Step::Sleep(until.min(now.saturating_add(DESCRIBE_EVERY))));
                    }
                }
                (id, until)
            }
            Phase::Finished => unreachable!("a completed launch has no further command"),
        };
        if now >= until {
            return Err(format!(
                "run `{}`'s list didn't find instance `{id}` before its deadline",
                self.run.as_str()
            ));
        }
        let command = reached.describe(&[run_filter(&self.run), ids_filter([&id])], until);
        self.phase = Phase::Listing { id, until };
        Ok(Step::Run(command))
    }
}

fn launched(output: Output) -> Result<InstanceId, String> {
    let bytes = output.map_err(launch_failure)?;
    let Launched {
        instances: [LaunchedInstance { instance_id }],
    } = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "`aws ec2 run-instances` returned an invalid reply at line {}, column {}. \
             The instance may still appear",
            error.line(),
            error.column()
        )
    })?;
    Ok(instance_id)
}

// The CLI can echo boot data in a diagnostic. Show only recognized codes from stderr.
#[derive(Debug, Deserialize)]
#[serde(tag = "Code")]
enum Rejection {
    AuthFailure,
    InvalidClientTokenId,
    UnauthorizedOperation,
    InvalidParameterValue,
    InstanceLimitExceeded,
    VcpuLimitExceeded,
    InsufficientInstanceCapacity,
    RequestLimitExceeded,
}

fn launch_failure(failure: Failure) -> String {
    const LAUNCH: &str = "`aws ec2 run-instances`";
    let (code, stderr) = match failure.cause {
        Cause::Unstarted | Cause::Expired => return failure.message,
        Cause::Unwatched | Cause::TimedOut => {
            return format!("{}. The instance may still appear", failure.message);
        }
        Cause::Exited { code: None, .. } => {
            return format!("{LAUNCH} ended on a signal. The instance may still appear");
        }
        Cause::Exited {
            code: Some(code),
            stderr,
        } => (code, stderr),
    };
    let advice = match code {
        2 | 252 => "check the launch arguments and AWS CLI version",
        253 => "check the AWS CLI configuration and credentials",
        254 => {
            let Ok(error) = serde_json::from_slice::<Rejection>(&stderr) else {
                return format!(
                    "{LAUNCH} failed with status 254. Check the launch template, permissions and capacity"
                );
            };
            let advice = match error {
                Rejection::AuthFailure | Rejection::InvalidClientTokenId => {
                    "check the AWS credentials"
                }
                Rejection::UnauthorizedOperation => "check IAM permissions for the launch",
                Rejection::InvalidParameterValue => "check the launch template and its parameters",
                Rejection::InstanceLimitExceeded | Rejection::VcpuLimitExceeded => {
                    "check the EC2 quotas for this region"
                }
                Rejection::InsufficientInstanceCapacity => {
                    "try another instance type or availability zone"
                }
                Rejection::RequestLimitExceeded => "wait for the EC2 request rate to fall",
            };
            return format!("{LAUNCH} failed with {error:?}: {advice}");
        }
        _ => "check for a late instance before retrying",
    };
    format!("{LAUNCH} failed with status {code}: {advice}")
}

fn with_error_code(mut command: Command) -> Command {
    command
        .env
        .push(("AWS_CLI_ERROR_FORMAT".into(), "json".into()));
    command
}

impl Instances {
    fn timer(&self, run: &RunTag, id: &InstanceId, hard_end: HardEnd, by: Duration) -> Command {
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
        self.reached.command(&CALLS.set_timer, &args, by)
    }
}

impl Reached {
    fn command(&self, call: &'static Call, args: &[&str], by: Duration) -> Command {
        Command {
            program: "aws",
            arguments: self.region.arguments(call, args).map(Into::into).collect(),
            retain_env: aws::CALL_ENVIRONMENT,
            env: aws::RETRIES
                .map(|(name, value)| (name.into(), value.into()))
                .into(),
            input: None,
            by,
        }
    }

    fn describe(&self, filters: &[String], by: Duration) -> Command {
        let mut args = vec!["--filters"];
        args.extend(filters.iter().map(String::as_str));
        self.command(&CALLS.describe, &args, by)
    }
}

fn decode<T: DeserializeOwned>(call: &Call, output: Output) -> Result<T, String> {
    aws::decode(call, &output.map_err(|failure| failure.message)?)
}

struct Instance {
    state: State,
    ours: bool,
    client_token: Option<String>,
}

fn described(output: Output, run: &RunTag) -> Result<BTreeMap<InstanceId, Instance>, String> {
    let Reservations { reservations } = decode(&CALLS.describe, output)?;
    let mut found = BTreeMap::new();
    for item in reservations.into_iter().flat_map(|r| r.instances) {
        let ours = item
            .tags
            .iter()
            .any(|tag| tag.key == RUN_TAG && tag.value == run.as_str());
        let instance = Instance {
            state: item.state.name,
            ours,
            client_token: item.client_token,
        };
        if found.insert(item.instance_id, instance).is_some() {
            return Err("EC2 described the same instance more than once".into());
        }
    }
    Ok(found)
}

fn owned(output: Output, run: &RunTag, id: &InstanceId) -> Result<bool, String> {
    Ok(described(output, run)?
        .get(id)
        .is_some_and(|item| item.ours))
}

// Both names exclude NUL. The digest fits EC2's 64 ASCII characters and
// can be reconstructed after a crash without the RunInstances response.
fn client_token(run: &RunTag, name: &Name) -> Sha256Digest {
    let digest = Sha256::new_with_prefix(run.as_str())
        .chain_update([0])
        .chain_update(name.as_str())
        .finalize();
    Sha256Digest::from(<[u8; 32]>::from(digest))
}

struct Locate<'a> {
    reached: &'a Reached,
    run: RunTag,
    token: Sha256Digest,
    until: Option<Duration>,
    pause: Duration,
}

impl Job<Result<SandboxId, String>> for Locate<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<SandboxId, String>> {
        let until = *self
            .until
            .get_or_insert_with(|| now.saturating_add(LOCATE_TIMEOUT));
        if now >= until {
            return Step::Done(Err(format!(
                "EC2 has not confirmed the launch for run `{}`; the instance may still appear",
                self.run.as_str()
            )));
        }
        let Some(output) = output else {
            let filters = [
                run_filter(&self.run),
                format!("Name=client-token,Values={}", self.token.hex()),
            ];
            return Step::Run(self.reached.describe(&filters, until));
        };
        let mut found = match described(output, &self.run) {
            Ok(found) => found,
            Err(why) => return Step::Done(Err(why)),
        };
        let Some((id, instance)) = found.pop_first() else {
            // An accepted launch can be absent from DescribeInstances.
            let retry = until.min(now.saturating_add(self.pause));
            self.pause = self.pause.saturating_mul(2);
            return Step::Sleep(retry);
        };
        if !found.is_empty() {
            return Step::Done(Err("EC2 returned multiple instances for one launch".into()));
        }
        if !instance.ours || instance.client_token.as_deref() != Some(self.token.hex()) {
            return Step::Done(Err(format!(
                "EC2 did not confirm the run tag and launch token for instance `{id}`"
            )));
        }
        Step::Done(Ok(id.sandbox()))
    }
}

struct Confirm<'a> {
    reached: &'a Reached,
    run: RunTag,
    id: InstanceId,
}

impl Job<Result<(), String>> for Confirm<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<(), String>> {
        let Some(output) = output else {
            return Step::Run(self.reached.describe(
                &[ids_filter([&self.id])],
                now.saturating_add(aws::CALL_TIMEOUT),
            ));
        };
        // A launch can appear after a negative lookup. Preserve its schedule and claim.
        Step::Done(match owned(output, &self.run, &self.id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "EC2 has not confirmed instance `{}` for run `{}`",
                self.id,
                self.run.as_str()
            )),
            Err(why) => Err(why),
        })
    }
}

struct List<'a> {
    reached: &'a Reached,
    run: RunTag,
}

impl Job<Result<Vec<Listed>, String>> for List<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<Vec<Listed>, String>> {
        let Some(output) = output else {
            return Step::Run(self.reached.describe(
                &[run_filter(&self.run)],
                now.saturating_add(aws::CALL_TIMEOUT),
            ));
        };
        Step::Done(described(output, &self.run).map(|found| {
            found
                .into_iter()
                .filter(|(_, item)| item.ours)
                .filter_map(|(instance_id, item)| {
                    // `ec2-boot` runs once, so stopping or stopped instances never serve again.
                    let ended = match item.state {
                        State::Pending | State::Running => false,
                        State::ShuttingDown | State::Stopping | State::Stopped => true,
                        State::Terminated => return None,
                    };
                    let id = SandboxId::from(instance_id.0);
                    Some(Listed { id, ended })
                })
                .collect()
        }))
    }
}

struct ReadConsole<'a> {
    reached: &'a Reached,
    run: RunTag,
    id: SandboxId,
    phase: ConsolePhase,
}

#[derive(Clone, Copy)]
enum ConsolePhase {
    Verify,
    Read,
}

impl Job<Result<Console, String>> for ReadConsole<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<Console, String>> {
        let not_ours = || {
            Step::Done(Err(format!(
                "`{}` is no sandbox of run `{}`: name one that the run's list finds",
                self.id.as_str().escape_debug(),
                self.run.as_str()
            )))
        };
        let Ok(id) = InstanceId::try_from(self.id.as_str().to_owned()) else {
            return not_ours();
        };
        let by = now.saturating_add(aws::CALL_TIMEOUT);
        match (self.phase, output) {
            (ConsolePhase::Verify, None) => {
                Step::Run(self.reached.describe(&[ids_filter([&id])], by))
            }
            (ConsolePhase::Verify, Some(result)) => {
                match owned(result, &self.run, &id) {
                    Ok(true) => {}
                    Ok(false) => return not_ours(),
                    Err(why) => return Step::Done(Err(why)),
                }
                self.phase = ConsolePhase::Read;
                Step::Run(self.reached.command(
                    &CALLS.console,
                    &["--instance-id", &id.0, "--latest"],
                    by,
                ))
            }
            (ConsolePhase::Read, Some(result)) => Step::Done(decode(&CALLS.console, result).map(
                |ConsoleOutput { output }| {
                    let output = output.unwrap_or_default();
                    let text = boot_lines(&output).flat_map(|line| [line, "\n"]).collect();
                    Console { text }
                },
            )),
            (ConsolePhase::Read, None) => unreachable!("the console command must return a result"),
        }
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
        self.0.div_ceil(60).saturating_mul(60)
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
    client_token: Option<String>,
    #[serde(default)]
    tags: Vec<Tag>,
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
