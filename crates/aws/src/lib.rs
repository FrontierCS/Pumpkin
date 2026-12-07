//! AWS's command line, `aws`, as Pumpkin runs it ([`Cli`]), parsed AWS identifiers, and EC2's
//! instance metadata ([`imds`]).
//!
//! `Cli` runs only a declared [`Call`], which states what IAM must allow of it. So a principal's
//! policy is what its code's calls state ([`iam::policy`]).
//!
//! Every call `aws` makes is in the region its [`Cli`] was made for, with the credentials that
//! `aws` finds on its own, which on an EC2 instance are the instance's role. No variable of this
//! process's environment, such as `AWS_REGION` or `AWS_PROFILE`, steers `aws` to another region
//! or account.

use std::fmt;
use std::process::Command;
use std::time::Duration;

pub use problem::Problem;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stdx::Deadline;
use stdx::process::{self, Echo, Environment, Failure, Run};

use crate::iam::Call;

pub mod iam;
pub mod imds;
mod problem;

// Every command a provider runs is one AWS answers at once, in one page. Throttled, `aws` tries
// again ([`RETRIES`]), waiting about 7 min in all at most; it gives up on a connection, and on a
// read that gets nothing, after 60 s each. So past 10 min a command is hung, as on a credentials
// process that never ends, or AWS is out, and only a bound turns that into a failure, rather
// than a wait without end.
const CALL_TIMEOUT: Duration = Duration::from_mins(10);

/// The variables of `aws`'s own that set how it retries a request, which it gets beside
/// [`CALL_ENVIRONMENT`]: 25 attempts in all, in its standard mode.
// AWS throttles a burst of calls, as when many runs are launched at once, and `aws`, which makes
// 3 attempts by default, then fails runs that only had to wait. Its standard mode waits a random
// time before each retry, up to twice the last bound, from 1 s to 20 s at most, so 25 attempts
// wait 7 min at most, half that on average; legacy mode, which a configuration may name, has no
// such cap.
const RETRIES: [(&str, &str); 2] = [("AWS_MAX_ATTEMPTS", "25"), ("AWS_RETRY_MODE", "standard")];

/// What `aws` gets of this process's environment: what it needs to find its own configuration.
// `HOME`, for `~/.aws`; `PATH`, for the programs its configuration may run for credentials; and
// its own variables for where that configuration lives. Any other variable of its, such as
// `AWS_REGION`, `AWS_PROFILE` or `AWS_ACCESS_KEY_ID`, would steer it past the region it is given.
const CALL_ENVIRONMENT: Environment = Environment::Only(&[
    "HOME",
    "PATH",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
]);

/// An AWS region, such as `us-west-1`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct Region(String);

impl Region {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Region {
    type Error = String;

    fn try_from(region: String) -> Result<Self, Self::Error> {
        let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        let holds = (region.split('-')).all(|word| !word.is_empty() && word.bytes().all(allowed));
        if !holds {
            return Err(format!(
                "`{}` is not an AWS region: use one such as `us-west-1`",
                region.escape_debug()
            ));
        }
        Ok(Self(region))
    }
}

/// An AWS ECR registry host, such as `123456789012.dkr.ecr.us-west-1.amazonaws.com`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EcrHost {
    partition: &'static str,
    region: Region,
    account: String,
}

impl EcrHost {
    pub fn parse(host: &str) -> Option<Self> {
        let lower = host.to_ascii_lowercase();
        let (account, rest, dualstack) = if let Some((a, r)) = lower.split_once(".dkr.ecr.") {
            (a, r, false)
        } else if let Some((a, r)) = lower.split_once(".dkr.ecr-fips.") {
            (a, r, false)
        } else if let Some((a, r)) = lower.split_once(".dkr-ecr.") {
            (a, r, true)
        } else if let Some((a, r)) = lower.split_once(".dkr-ecr-fips.") {
            (a, r, true)
        } else {
            return None;
        };
        if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (region, suffix) = rest.split_once('.')?;
        let partition = match (dualstack, suffix) {
            (false, "amazonaws.com") | (true, "on.aws") => {
                if region.starts_with("us-gov-") {
                    "aws-us-gov"
                } else {
                    "aws"
                }
            }
            (false, "amazonaws.com.cn") => "aws-cn",
            (false, "c2s.ic.gov") => "aws-iso",
            (false, "sc2s.sgov.gov") => "aws-iso-b",
            _ => return None,
        };
        let region = Region::try_from(region.to_owned()).ok()?;
        Some(Self {
            partition,
            region,
            account: account.to_owned(),
        })
    }

    pub fn repository_arn(&self, repository: &str) -> String {
        format!(
            "arn:{}:ecr:{}:{}:repository/{repository}",
            self.partition,
            self.region.as_str(),
            self.account
        )
    }
}

/// The ARN of an IAM role, such as `arn:aws:iam::123456789012:role/pumpkin-timer`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct RoleArn {
    arn: String,
    /// The AWS partition it is in, such as `aws`.
    partition: String,
}

impl RoleArn {
    pub fn as_str(&self) -> &str {
        &self.arn
    }

    pub fn partition(&self) -> &str {
        &self.partition
    }
}

impl From<RoleArn> for String {
    fn from(role: RoleArn) -> Self {
        role.arn
    }
}

impl TryFrom<String> for RoleArn {
    type Error = String;

    fn try_from(arn: String) -> Result<Self, Self::Error> {
        // `arn:<partition>:iam::<account>:role/<name>`; AWS refuses a role it doesn't hold.
        let parts = (arn.strip_prefix("arn:")).and_then(|rest| rest.split_once(":iam::"));
        let partition = parts.filter(|(partition, rest)| {
            !partition.is_empty() && !partition.contains(':') && rest.contains(":role/")
        });
        let Some((partition, _)) = partition else {
            return Err(format!(
                "`{}` is not an IAM role's ARN: use one such as \
                 `arn:aws:iam::123456789012:role/pumpkin-timer`",
                arn.escape_debug()
            ));
        };
        let partition = partition.to_owned();
        Ok(Self { arn, partition })
    }
}

/// The ARN of an SSM parameter, such as
/// `arn:aws:ssm:us-west-1:123456789012:parameter/pumpkin-alice/settings`. SSM's calls take it in
/// place of the parameter's name, in the parameter's region.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct ParameterArn {
    arn: String,
    partition: String,
    region: Region,
    account: String,
}

impl ParameterArn {
    pub fn as_str(&self) -> &str {
        &self.arn
    }

    /// The AWS partition it is in, such as `aws`.
    pub fn partition(&self) -> &str {
        &self.partition
    }

    /// The region that holds it. A call on it is made there.
    pub fn region(&self) -> &Region {
        &self.region
    }

    /// The ID of the account that holds it.
    pub fn account(&self) -> &str {
        &self.account
    }
}

impl fmt::Display for ParameterArn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.arn.fmt(f)
    }
}

impl From<ParameterArn> for String {
    fn from(parameter: ParameterArn) -> Self {
        parameter.arn
    }
}

impl TryFrom<String> for ParameterArn {
    type Error = String;

    fn try_from(arn: String) -> Result<Self, Self::Error> {
        // `arn:<partition>:ssm:<region>:<account>:parameter/<name>`. The name leaves out its
        // leading `/`, and holds a-z, A-Z, 0-9, `_`, `.`, `-` and `/`, as SSM's API says of a
        // name. GetParameter takes an ARN in place of the name:
        // https://github.com/boto/botocore/blob/45d5dde95e31f22f0ffeea5a790ea2ea79d1035c/botocore/data/ssm/2014-11-06/service-2.json#L15336
        // https://github.com/boto/botocore/blob/45d5dde95e31f22f0ffeea5a790ea2ea79d1035c/botocore/data/ssm/2014-11-06/service-2.json#L9259-L9261
        let parts: Vec<&str> = arn.splitn(6, ':').collect();
        let name = |name: &str| {
            let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"_.-/".contains(&byte);
            !name.is_empty() && !name.starts_with('/') && name.bytes().all(allowed)
        };
        let parsed = match parts[..] {
            ["arn", partition, "ssm", region, account, resource]
                if !partition.is_empty()
                    && account.len() == 12
                    && account.bytes().all(|byte| byte.is_ascii_digit())
                    && resource.strip_prefix("parameter/").is_some_and(name) =>
            {
                let region = Region::try_from(region.to_owned()).ok();
                region.map(|region| (partition.to_owned(), region, account.to_owned()))
            }
            _ => None,
        };
        let Some((partition, region, account)) = parsed else {
            return Err(format!(
                "`{}` is not an SSM parameter's ARN: use one such as \
                 `arn:aws:ssm:us-west-1:123456789012:parameter/pumpkin-alice/settings`",
                arn.escape_debug()
            ));
        };
        Ok(Self {
            arn,
            partition,
            region,
            account,
        })
    }
}

/// An IAM instance profile, as IAM describes it ([`Cli::instance_profile`]).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InstanceProfile {
    pub arn: String,
    pub roles: Vec<ProfileRole>,
}

/// A role that an instance profile holds, by its ARN.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ProfileRole {
    pub arn: String,
}

/// When an `aws` command is killed if it hasn't ended.
#[derive(Clone, Copy)]
pub enum Bound {
    /// 10 min after it starts (`CALL_TIMEOUT`).
    Call,
    /// At a create's deadline, `provider::Create::by`, as this deadline.
    Create(Deadline),
    /// At an explicit caller-provided deadline.
    By(Deadline),
}

/// The `aws` command line, AWS CLI v2, found on `PATH`, run in one region, given only the
/// environment that finds its own configuration.
#[derive(Debug)]
pub struct Cli {
    region: Region,
    version: String,
}

impl Cli {
    /// The command line, run in `region`, with the version `aws --version` printed.
    pub fn connect(region: Region) -> Result<Self, String> {
        Self::connect_bounded(region, Bound::Call)
    }

    /// As [`connect`](Self::connect), killing `aws --version` at `bound`.
    pub fn connect_bounded(region: Region, bound: Bound) -> Result<Self, String> {
        let how = bounded(bound).named("aws --version");
        let output = process::run(aws().arg("--version"), how).map_err(|failure| {
            match failure {
                // Version 1, which some package managers install, takes none of the options that
                // every other command gives, such as `--no-cli-pager`.
                Failure::Unstarted { name, error, .. } => Failure::Unstarted {
                    name,
                    error,
                    expected: "install AWS CLI v2 on `PATH`".to_owned(),
                },
                failure @ (Failure::Unwatched { .. }
                | Failure::Unended { .. }
                | Failure::Exited { .. }) => failure,
            }
            .to_string()
        })?;
        let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok(Self { region, version })
    }

    /// What `aws --version` printed, such as `aws-cli/2.38.1 Python/3.14.6 Linux/…`.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Runs `call` with `args`, its options, killed at `bound`, and parses the JSON it prints.
    pub fn json<T: DeserializeOwned>(
        &self,
        call: &'static Call,
        args: &[&str],
        bound: Bound,
    ) -> Result<T, String> {
        serde_json::from_slice(&self.run(call, args, bound)?).map_err(|error| {
            format!(
                "the JSON `{}` printed isn't of the form expected: {error}",
                shown(call)
            )
        })
    }

    /// Reads the instance profile named `name` with `call`, an `iam get-instance-profile`.
    pub fn instance_profile(
        &self,
        call: &'static Call,
        name: &str,
    ) -> Result<InstanceProfile, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Got {
            instance_profile: InstanceProfile,
        }
        let args = ["--instance-profile-name", name];
        let Got { instance_profile } = self.json(call, &args, Bound::Call)?;
        Ok(instance_profile)
    }

    /// Runs `call` with `args`, its options, killed at `bound`, and returns what it prints on
    /// standard output.
    pub fn run(&self, call: &'static Call, args: &[&str], bound: Bound) -> Result<Vec<u8>, String> {
        let output = process::run(&mut self.command(call, args), bounded(bound));
        Ok(output.map_err(|failure| failure.to_string())?.stdout)
    }

    /// As [`run`](Self::run) does, but returns `None` if AWS reports that what it names doesn't
    /// exist (`ResourceNotFoundException`).
    pub fn run_found(
        &self,
        call: &'static Call,
        args: &[&str],
        bound: Bound,
    ) -> Result<Option<Vec<u8>>, String> {
        // How AWS CLI v2 writes the code of an error that AWS reports.
        let absent = "An error occurred (ResourceNotFoundException)";
        match process::run(&mut self.command(call, args), bounded(bound)) {
            Ok(output) => Ok(Some(output.stdout)),
            Err(failure) if failure.reported().contains(absent) => Ok(None),
            Err(failure) => Err(failure.to_string()),
        }
    }

    fn command(&self, call: &Call, args: &[&str]) -> Command {
        let mut command = aws();
        // After `args`, so that a failure is named by the command they give, as `aws` takes its
        // global options anywhere: its parser of them reads every argument, and leaves the rest
        // to the command.
        // https://github.com/aws/aws-cli/blob/7372e144ac4a20def37cc46ba60f1bcce4aec215/awscli/clidriver.py#L454-L460
        command.args(call.command()).args(args).args([
            "--no-cli-pager",
            "--output",
            "json",
            "--region",
            &self.region.0,
        ]);
        command
    }
}

fn aws() -> Command {
    let mut command = stdx::process::command("aws", CALL_ENVIRONMENT);
    command.envs(RETRIES);
    command
}

/// A silent run of an `aws` command, killed at `bound`.
fn bounded(bound: Bound) -> Run<'static> {
    let bound = match bound {
        Bound::Call => process::Bound::Within(CALL_TIMEOUT),
        Bound::Create(by) | Bound::By(by) => process::Bound::By(by),
    };
    Run::new(bound, Echo::Silent)
}

/// How an error shows `call`'s command, such as `aws ec2 describe-images`, without its options,
/// which can be long.
fn shown(call: &Call) -> String {
    let [service, operation] = call.command();
    format!("aws {service} {operation}")
}
