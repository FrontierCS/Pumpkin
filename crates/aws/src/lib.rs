//! Native `SigV4` AWS HTTP client ([`Client`]), parsed AWS identifiers, IAM policy declarations
//! ([`iam`]), and EC2 instance metadata ([`imds`]).
//!
//! `Client` executes only a declared [`Call`], which states what IAM must allow of it. So a
//! principal's policy is what its code's calls state ([`iam::policy`]).
//!
//! Every call targets the region its [`Client`] was constructed for, authenticating via
//! environment variables, an AWS CLI v2 `export-credentials` fallback for local profiles, or
//! EC2 `IMDSv2` instance-role credentials.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;

use serde::{Deserialize, Serialize};
use stdx::Deadline;

use crate::credentials::{CacheInit, CredentialCache};
use crate::endpoint::EndpointOverride;
use crate::iam::Call;
use crate::services::iam::{ContextEntry, EvaluationResult};
use crate::transport::{CALL_TIMEOUT, Transport, TransportInit, system_roots};

mod credentials;
#[doc(hidden)]
pub mod endpoint;
mod error;
pub mod iam;
pub mod imds;
mod problem;
mod query;
mod services;
#[doc(hidden)]
pub mod sigv4;
mod transport;
mod xml;

pub use credentials::Credentials;
#[doc(hidden)]
pub use credentials::{ClockSource, CredentialError, Env};
pub use error::{AwsError, ErrorKind, Operation};
pub use problem::Problem;
pub use services::{ec2, scheduler, sts};
#[doc(hidden)]
pub use transport::Sleeper;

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

/// An IAM instance profile, as IAM describes it ([`Client::iam_get_instance_profile`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceProfile {
    pub arn: String,
    pub roles: Vec<ProfileRole>,
}

/// A role that an instance profile holds, by its ARN.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRole {
    pub arn: String,
}

/// Deadline bound for an AWS API call or connect operation.
#[derive(Clone, Copy, Debug)]
pub enum Bound {
    /// 10 minutes after the call starts (`CALL_TIMEOUT`).
    Call,
    /// At a caller-provided deadline.
    By(Deadline),
}

impl Bound {
    fn to_deadline(self) -> Deadline {
        match self {
            Self::Call => Deadline::after(CALL_TIMEOUT),
            Self::By(deadline) => deadline,
        }
    }
}

/// Injectable environment, clock, sleeper, and endpoint overrides for offline tests.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub env: Env,
    pub clock: ClockSource,
    pub sleeper: Sleeper,
    pub imds_base: String,
    pub export_program: OsString,
    pub endpoint_override: Option<String>,
    pub static_credentials: Option<Credentials>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            env: Env::Process,
            clock: ClockSource::system(),
            sleeper: Sleeper::Real,
            imds_base: imds::BASE.to_owned(),
            export_program: OsString::from("aws"),
            endpoint_override: None,
            static_credentials: None,
        }
    }
}

/// Synchronous `SigV4` AWS client pinned to one region and bounded by [`Bound`].
#[derive(Debug)]
pub struct Client {
    transport: Box<Transport>,
}

impl Client {
    /// Connects in `region`, validating endpoint/TLS configuration and resolving credentials.
    pub fn connect(region: Region) -> Result<Self, String> {
        Self::connect_inner(region, ClientConfig::default(), Bound::Call)
    }

    /// Connects in `region`, bounding initial credential resolution to `bound`.
    pub fn connect_bounded(region: Region, bound: Bound) -> Result<Self, String> {
        Self::connect_inner(region, ClientConfig::default(), bound)
    }

    #[doc(hidden)]
    pub fn connect_with_config(
        region: Region,
        config: ClientConfig,
        bound: Bound,
    ) -> Result<Self, String> {
        Self::connect_inner(region, config, bound)
    }

    #[doc(hidden)]
    pub fn for_testing(
        region: Region,
        endpoint: String,
        credentials: Credentials,
    ) -> Result<Self, String> {
        let config = ClientConfig {
            env: Env::Map(BTreeMap::new()),
            clock: ClockSource::system(),
            sleeper: Sleeper::Noop,
            imds_base: imds::BASE.to_owned(),
            export_program: OsString::from("aws"),
            endpoint_override: Some(endpoint),
            static_credentials: Some(credentials),
        };
        Self::connect_inner(region, config, Bound::Call)
    }

    fn connect_inner(region: Region, config: ClientConfig, bound: Bound) -> Result<Self, String> {
        let endpoint_override = resolve_endpoint_override(&config)?;
        let roots = system_roots(&config.env)?;
        let credentials = CredentialCache::connect(
            CacheInit {
                env: config.env.clone(),
                region: region.clone(),
                imds_base: config.imds_base,
                export_program: config.export_program,
                static_credentials: config.static_credentials,
                clock: config.clock,
                sleeper: config.sleeper.clone(),
            },
            bound.to_deadline(),
        )?;
        let transport = Box::new(Transport::new(TransportInit {
            roots,
            env: config.env,
            region,
            endpoint_override,
            credentials,
            sleeper: config.sleeper,
        }));
        Ok(Self { transport })
    }

    /// Calls `sts:GetCallerIdentity` using the declared `call`.
    pub fn sts_get_caller_identity(
        &self,
        call: &'static Call,
        bound: Bound,
    ) -> Result<sts::CallerIdentity, AwsError> {
        assert_call(call, Operation::StsGetCallerIdentity);
        services::sts::get_caller_identity(&self.transport, bound.to_deadline())
    }

    /// Calls `ec2:RunInstances` using the declared `call` and returns the new instance ID.
    pub fn ec2_run_instances(
        &self,
        call: &'static Call,
        req: &ec2::RunInstances<'_>,
        bound: Bound,
    ) -> Result<String, AwsError> {
        assert_call(call, Operation::Ec2RunInstances);
        services::ec2::run_instances(&self.transport, req, bound.to_deadline())
    }

    /// Calls paginated `ec2:DescribeInstances` using the declared `call`.
    pub fn ec2_describe_instances(
        &self,
        call: &'static Call,
        filters: &[ec2::Filter<'_>],
        bound: Bound,
    ) -> Result<Vec<ec2::Instance>, AwsError> {
        assert_call(call, Operation::Ec2DescribeInstances);
        services::ec2::describe_instances(&self.transport, filters, bound.to_deadline())
    }

    /// Calls `ec2:TerminateInstances` for `ids` using the declared `call`.
    pub fn ec2_terminate_instances(
        &self,
        call: &'static Call,
        ids: &[&str],
        bound: Bound,
    ) -> Result<(), AwsError> {
        assert_call(call, Operation::Ec2TerminateInstances);
        services::ec2::terminate_instances(&self.transport, ids, bound.to_deadline())
    }

    /// Calls `ec2:StartInstances` for `ids` using the declared `call`.
    pub fn ec2_start_instances(
        &self,
        call: &'static Call,
        ids: &[&str],
        bound: Bound,
    ) -> Result<(), AwsError> {
        assert_call(call, Operation::Ec2StartInstances);
        services::ec2::start_instances(&self.transport, ids, bound.to_deadline())
    }

    /// Calls `ec2:GetConsoleOutput` (`Latest=true`) and returns lossy-UTF-8 decoded output.
    pub fn ec2_get_console_output(
        &self,
        call: &'static Call,
        instance_id: &str,
        bound: Bound,
    ) -> Result<String, AwsError> {
        assert_call(call, Operation::Ec2GetConsoleOutput);
        services::ec2::get_console_output(&self.transport, instance_id, bound.to_deadline())
    }

    /// Calls paginated `ec2:DescribeLaunchTemplateVersions` for one template version.
    pub fn ec2_describe_launch_template_versions(
        &self,
        call: &'static Call,
        template_id: &str,
        version: u64,
        bound: Bound,
    ) -> Result<Vec<ec2::LaunchTemplateData>, AwsError> {
        assert_call(call, Operation::Ec2DescribeLaunchTemplateVersions);
        services::ec2::describe_launch_template_versions(
            &self.transport,
            template_id,
            version,
            bound.to_deadline(),
        )
    }

    /// Calls `scheduler:CreateSchedule` using the declared `call`.
    pub fn scheduler_create_schedule(
        &self,
        call: &'static Call,
        req: &scheduler::CreateSchedule<'_>,
        bound: Bound,
    ) -> Result<(), AwsError> {
        assert_call(call, Operation::SchedulerCreateSchedule);
        services::scheduler::create_schedule(&self.transport, req, bound.to_deadline())
    }

    /// Calls `scheduler:DeleteSchedule` using the declared `call`.
    pub fn scheduler_delete_schedule(
        &self,
        call: &'static Call,
        group: &str,
        name: &str,
        bound: Bound,
    ) -> Result<scheduler::DeleteOutcome, AwsError> {
        assert_call(call, Operation::SchedulerDeleteSchedule);
        services::scheduler::delete_schedule(&self.transport, group, name, bound.to_deadline())
    }

    /// Calls `ssm:GetParameter` and returns the parameter's string value.
    pub fn ssm_get_parameter(
        &self,
        call: &'static Call,
        name: &str,
        bound: Bound,
    ) -> Result<String, AwsError> {
        assert_call(call, Operation::SsmGetParameter);
        services::ssm::get_parameter(&self.transport, name, bound.to_deadline())
    }

    /// Calls `iam:GetInstanceProfile` for `name` using the declared `call`.
    pub fn iam_get_instance_profile(
        &self,
        call: &'static Call,
        name: &str,
        bound: Bound,
    ) -> Result<InstanceProfile, AwsError> {
        assert_call(call, Operation::IamGetInstanceProfile);
        services::iam::get_instance_profile(&self.transport, name, bound.to_deadline())
    }

    pub(crate) fn iam_simulate_principal_policy(
        &self,
        call: &'static Call,
        principal: &str,
        actions: &[&str],
        resources: &[&str],
        context: &[ContextEntry<'_>],
        bound: Bound,
    ) -> Result<Vec<EvaluationResult>, AwsError> {
        assert_call(call, Operation::IamSimulatePrincipalPolicy);
        services::iam::simulate_principal_policy(
            &self.transport,
            principal,
            actions,
            resources,
            context,
            bound.to_deadline(),
        )
    }
}

fn assert_call(call: &Call, expected: Operation) {
    assert_eq!(
        call.operation(),
        expected,
        "declared IAM Call must match AWS operation"
    );
}

fn resolve_endpoint_override(config: &ClientConfig) -> Result<Option<EndpointOverride>, String> {
    if let Some(raw) = config.endpoint_override.as_deref() {
        if raw.is_empty() {
            return Ok(None);
        }
        return EndpointOverride::parse(raw).map(Some);
    }
    let Some(raw) = config.env.get_non_empty_os("AWS_ENDPOINT_URL") else {
        return Ok(None);
    };
    let text = raw
        .to_str()
        .ok_or_else(|| "AWS_ENDPOINT_URL contains non-UTF-8 bytes".to_owned())?;
    EndpointOverride::parse(text).map(Some)
}
