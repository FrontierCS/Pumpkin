//! [`Cli`] runs AWS operations declared by [`Call`]. The client selects the region
//! and lets the AWS CLI resolve credentials from its own configuration.

use std::fmt;
use std::process::Command;
use std::time::Duration;

pub use problem::Problem;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stdx::Deadline;
use stdx::process::{self, Echo, Environment, Failure, Run};

use crate::iam::Allow;

pub mod iam;
pub mod imds;
mod problem;

// Allow the CLI to back off during bursts of throttling, but bound the
// whole command in case a credential process or the service stops responding.
const CALL_TIMEOUT: Duration = Duration::from_mins(10);

const RETRIES: [(&str, &str); 2] = [("AWS_MAX_ATTEMPTS", "25"), ("AWS_RETRY_MODE", "standard")];

// Pass configuration locations without inheriting a caller's region,
// profile selection or inline credentials.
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
    /// Apply the default timeout for one CLI invocation.
    Call,
    /// At a caller-provided deadline.
    By(Deadline),
}

/// A CLI operation and the permissions its caller needs. The same declaration
/// drives command execution and IAM policy generation.
#[derive(Debug)]
pub struct Call {
    command: [&'static str; 2],
    allow: Option<Allow>,
    also: &'static [Allow],
}

impl Call {
    /// Give the service and operation as the CLI spells them.
    pub const fn new(command: [&'static str; 2], allow: Allow) -> Self {
        Self {
            command,
            allow: Some(allow),
            also: &[],
        }
    }

    /// Declare a call that requires no IAM allow statement.
    pub const fn open(command: [&'static str; 2]) -> Self {
        Self {
            command,
            allow: None,
            also: &[],
        }
    }

    /// Include permissions for additional actions, such as tagging resources at launch.
    #[must_use]
    pub const fn also(self, also: &'static [Allow]) -> Self {
        Self { also, ..self }
    }

    pub fn allows(&self) -> impl Iterator<Item = &Allow> {
        self.allow.iter().chain(self.also)
    }
}

#[derive(Debug)]
pub struct Cli {
    region: Region,
}

impl Cli {
    /// The command line, run in `region`, once `aws --version` succeeds.
    pub fn connect(region: Region) -> Result<Self, String> {
        Self::connect_bounded(region, Bound::Call)
    }

    /// As [`connect`](Self::connect), killing `aws --version` at `bound`.
    pub fn connect_bounded(region: Region, bound: Bound) -> Result<Self, String> {
        let how = bounded(bound).named("aws --version");
        process::run(aws().arg("--version"), how).map_err(|failure| {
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
        Ok(Self { region })
    }

    /// Runs `call` with `args`, its options, killed at `bound`, and parses the JSON it prints.
    pub fn json<T: DeserializeOwned>(
        &self,
        call: &'static Call,
        args: &[&str],
        bound: Bound,
    ) -> Result<T, String> {
        let bytes = self
            .execute(call, args, bound)
            .map_err(|failure| failure.to_string())?;
        serde_json::from_slice(&bytes).map_err(|error| {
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
        self.execute(call, args, bound)
            .map_err(|failure| failure.to_string())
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
        match self.execute(call, args, bound) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(failure) if failure.reported().contains(absent) => Ok(None),
            Err(failure) => Err(failure.to_string()),
        }
    }

    fn execute(&self, call: &Call, args: &[&str], bound: Bound) -> Result<Vec<u8>, Failure> {
        let mut command = aws();
        // Keep the service and operation first so failures identify the call.
        command.args(call.command).args(args).args([
            "--no-cli-pager",
            "--output",
            "json",
            "--region",
            &self.region.0,
        ]);
        process::run(&mut command, bounded(bound)).map(|output| output.stdout)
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
        Bound::By(by) => process::Bound::By(by),
    };
    Run::new(bound, Echo::Silent)
}

// Diagnostics identify the call without including user-supplied arguments.
fn shown(call: &Call) -> String {
    let [service, operation] = call.command;
    format!("aws {service} {operation}")
}
