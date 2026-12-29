//! [`Cli`] runs AWS operations declared by [`Call`]. The client selects the region
//! and lets the AWS CLI resolve credentials from its own configuration.

use std::process::Command;
use std::time::Duration;

use process::{Environment, Failure, Run};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use stdx::Deadline;

pub mod ec2;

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
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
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

/// The ARN of an IAM role, such as `arn:aws:iam::123456789012:role/pumpkin-timer`.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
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

/// When an `aws` command is killed if it hasn't ended.
#[derive(Clone, Copy)]
pub enum Bound {
    /// Apply the default timeout for one CLI invocation.
    Call,
    /// At a caller-provided deadline.
    By(Deadline),
}

#[derive(Debug)]
pub struct Call {
    command: [&'static str; 2],
}

impl Call {
    /// Give the service and operation as the CLI spells them.
    pub const fn new(command: [&'static str; 2]) -> Self {
        Self { command }
    }
}

#[derive(Debug)]
pub struct Cli {
    region: Region,
}

impl Cli {
    /// The command line, run in `region`, once `aws --version` succeeds.
    pub fn connect(region: Region) -> Result<Self, String> {
        let how = bounded(Bound::Call).named("aws --version");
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

#[expect(
    clippy::disallowed_methods,
    reason = "the AWS CLI takes how often to try again in no other way"
)]
fn aws() -> Command {
    let mut command = process::command("aws", CALL_ENVIRONMENT);
    command.envs(RETRIES);
    command
}

/// A silent run of an `aws` command, killed at `bound`.
fn bounded(bound: Bound) -> Run<'static> {
    let bound = match bound {
        Bound::Call => process::Bound::Within(CALL_TIMEOUT),
        Bound::By(by) => process::Bound::By(by),
    };
    Run::new(bound)
}

// Diagnostics identify the call without including user-supplied arguments.
fn shown(call: &Call) -> String {
    let [service, operation] = call.command;
    format!("aws {service} {operation}")
}
