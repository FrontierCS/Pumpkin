use std::process::Command;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use stdx::Deadline;
use stdx::process::{self, Echo, Environment, Failure, Run};

use crate::iam::Call;
use crate::{CALL_ENVIRONMENT, CALL_TIMEOUT, RETRIES, Region, decode};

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
    /// Like `Call`, stopping early on a signal caught by the caller.
    Interruptible,
    /// At a caller-provided deadline.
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
        let how = bound.options().named("aws --version");
        let result =
            process::run_interruptible(aws().arg("--version"), how, &|| bound.interrupted());
        let output = result.map_err(|failure| {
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
        let output = output.ok_or("`aws --version` was interrupted")?;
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
        decode(call, &self.run(call, args, bound)?)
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
        let mut command = aws();
        command.args(self.region.arguments(call, args));
        let output =
            process::run_interruptible(&mut command, bound.options(), &|| bound.interrupted())
                .map_err(|failure| failure.to_string())?
                .ok_or_else(|| format!("`aws {}` was interrupted", call.command().join(" ")))?;
        Ok(output.stdout)
    }
}

fn aws() -> Command {
    let mut command = stdx::process::command("aws", Environment::Only(CALL_ENVIRONMENT));
    command.envs(RETRIES);
    command
}

impl Bound {
    fn interrupted(self) -> bool {
        matches!(self, Self::Interruptible) && stdx::signal::caught().is_some()
    }

    fn options(self) -> Run<'static> {
        let bound = match self {
            Self::Call | Self::Interruptible => process::Bound::Within(CALL_TIMEOUT),
            Self::By(by) => process::Bound::By(by),
        };
        Run::new(bound, Echo::Silent)
    }
}
