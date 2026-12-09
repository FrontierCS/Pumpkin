//! EC2 sandbox provider: runs each role instance as a container on its own EC2 instance,
//! isolated by run tag (`pumpkin:run`).
//!
//! # The envelope
//!
//! The operator provisions the AWS envelope once (security group, instance profile, image
//! repositories, launch templates, and `EventBridge` Scheduler termination group/role) and passes
//! it via [`Settings`]. Launch templates must boot an `x86_64` Nitro AMI with cloud-init, systemd,
//! containerd, iproute, ECR's credential helper, nftables, and curl, and delete ENIs/EBS volumes on
//! termination. Each launch overrides instance metadata options itself.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Duration;

use aws::sts::CallerIdentity;
use aws::{Bound, Client, Region, RoleArn};
use ec2_boot::{BOOT_IN_IMAGE, SANDBOXD_IN_IMAGE};
use engine::{BuildKit, Platform, Registry, RegistryTarget, RepositoryName};
use identity::Documents;
use provider::{
    Admits, Assets, Console, Create, Created, Creator, ImageRef, Listed, Meeting, Provider,
    PublishError, Ready, Reservation, Role, RunTag, SandboxId, SandboxdRef, Sweep, Undeleted,
};
use schema::ir::{self, CpuFlag, CpuModel, Image, Name};
use schema::sandbox::PrivateDial;
use schema::workflow::{Class, Offers, UsdPerHour};
use serde::Deserialize;
use serde_json::json;

use crate::iam::CALLS;
use crate::launch::{DESCRIBE_EVERY, LISTED_TIMEOUT, TERMINATED_TIMEOUT};

pub mod envelope;
pub mod iam;
mod identity;
mod launch;
mod user_data;

// Default startup budget: launch + boot + containerd/pulls + container start + sandboxd dial.
const STARTUP_SECONDS: NonZeroU64 = NonZeroU64::new(600 + 300 + 300 + 240 + 180 + 120).unwrap();

const MILLIS_PER_CPU: NonZeroU64 = NonZeroU64::new(ir::MILLIS_PER_CPU).unwrap();

const MIB: NonZeroU64 = NonZeroU64::new(1 << 20).unwrap();

/// AWS envelope settings deserialized from `[providers.<name>.ec2]`:
///
/// ```toml
/// region = "us-west-1"
/// images = { registry = "aws", roles = "pumpkin/roles", sandboxd = "pumpkin/sandboxd" }
/// timer = { group = "pumpkin", role_arn = "arn:aws:iam::123456789012:role/pumpkin-timer" }
/// classes.cpu = { template = "lt-0123456789abcdef0", version = 1, vcpus = 8, memory_mib = 8192 }
/// ```
// Omit `deny_unknown_fields` so controller jobs ignore newer keys; strict readers use
// `serde_ignored`.
#[derive(Debug, Deserialize)]
pub struct Settings {
    region: Region,
    classes: BTreeMap<Name, InstanceClass>,
    images: Images,
    timer: Timer,
}

/// Registry name and repositories holding role and `sandboxd` images.
#[derive(Clone, Debug, Deserialize)]
pub struct Images {
    pub registry: Name,
    pub roles: RepositoryName,
    pub sandboxd: RepositoryName,
}

pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, companions| {
        sandbox.needs.gpu.is_none() && companions == 0 && sandbox.assets.is_empty()
    }),
    companions: None,
    asset_path: None,
};

impl Settings {
    pub fn images(&self) -> &Images {
        &self.images
    }

    /// Classes offered by this envelope.
    pub fn classes(&self) -> BTreeMap<Name, Class> {
        let classes = (self.classes.iter()).map(|(name, class)| {
            let (cpu_millis, memory_bytes) = class.role_limits();
            let offers = Offers {
                cpu_millis,
                memory_bytes,
                gpu: None,
                cpu_features: class.cpu_features.clone(),
                cpu_model: class.cpu_model.clone(),
                companions: false,
                assets: false,
            };
            let class = Class {
                offers,
                startup_seconds: class.startup_seconds.unwrap_or(STARTUP_SECONDS),
                usd_per_hour: class.usd_per_hour,
            };
            (name.clone(), class)
        });
        classes.collect()
    }
}

// EventBridge Scheduler group and IAM role used to terminate instances past their hard end.
#[derive(Clone, Debug, Deserialize)]
struct Timer {
    group: GroupName,
    role_arn: RoleArn,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct GroupName(String);

impl TryFrom<String> for GroupName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
        if !(1..=64).contains(&name.len())
            || matches!(name.as_str(), "." | "..")
            || !name.bytes().all(allowed)
        {
            return Err(format!(
                "`{}` is not a schedule group's name: use one such as `pumpkin`, of 1 to 64 \
                 ASCII letters, digits, `-`, `_` and `.`, and not `.` or `..`",
                name.escape_debug()
            ));
        }
        Ok(Self(name))
    }
}

#[derive(Clone, Debug, Deserialize)]
struct InstanceClass {
    template: TemplateId,
    version: NonZeroU64,
    vcpus: NonZeroU64,
    memory_mib: MemoryMib,
    #[serde(default)]
    cpu_features: BTreeSet<CpuFlag>,
    cpu_model: Option<CpuModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usd_per_hour: Option<UsdPerHour>,
    startup_seconds: Option<NonZeroU64>,
}

impl InstanceClass {
    fn role_limits(&self) -> (NonZeroU64, NonZeroU64) {
        let memory_mib = self.memory_mib.0.get();
        let Some(left_mib) = NonZeroU64::new(memory_mib - reserved_mib(memory_mib)) else {
            unreachable!(
                "an instance of {memory_mib} MiB keeps all of it, though it keeps a quarter at most"
            )
        };
        (
            self.vcpus.saturating_mul(MILLIS_PER_CPU),
            left_mib.saturating_mul(MIB),
        )
    }
}

// Bounded so `mib * MIB` never overflows `u64`.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(try_from = "NonZeroU64")]
struct MemoryMib(NonZeroU64);

impl TryFrom<NonZeroU64> for MemoryMib {
    type Error = String;

    fn try_from(mib: NonZeroU64) -> Result<Self, String> {
        let most = u64::MAX / MIB.get();
        if mib.get() > most {
            return Err(format!(
                "`memory_mib` is {mib}: give at most {most}, the most MiB whose bytes fit in 64 bits"
            ));
        }
        Ok(Self(mib))
    }
}

// Reserves shrinking memory tiers for the kernel, OS, and containerd.
fn reserved_mib(memory_mib: u64) -> u64 {
    let tiers = [
        (4096, 25),
        (4096, 20),
        (8192, 10),
        (114_688, 6),
        (u64::MAX, 2),
    ];
    let mut left = memory_mib;
    let mut reserved = 0;
    for (size, percent) in tiers {
        let tier = left.min(size);
        reserved += tier * percent / 100;
        left -= tier;
    }
    reserved
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct TemplateId(String);

impl TryFrom<String> for TemplateId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        // Enforces canonical EC2 launch template ID syntax (`lt-` followed by 17 lowercase hex).
        let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        let digits = id.strip_prefix("lt-").filter(|digits| digits.len() == 17);
        if !digits.is_some_and(|digits| digits.bytes().all(hex)) {
            return Err(format!(
                "`{}` is not a launch template's ID: use one such as `lt-0123456789abcdef0`, \
                 as `aws ec2 describe-launch-templates` lists it",
                id.escape_debug()
            ));
        }
        Ok(Self(id))
    }
}

/// Connected EC2 sandbox provider with bounded AWS, registry, and BuildKit calls.
#[derive(Debug)]
pub struct Ec2<'e> {
    reached: Reached,
    buildkit: Option<&'e BuildKit>,
    classes: BTreeMap<Name, InstanceClass>,
    registry: Registry,
    images: Images,
    timer_role: RoleArn,
    ready: Ready,
    documents: Documents,
    listed_timeout: Duration,
}

impl<'e> Ec2<'e> {
    /// Verifies AWS credentials and both image repositories and returns a ready provider.
    pub fn connect(
        settings: &Settings,
        registry: Registry,
        buildkit: &'e BuildKit,
    ) -> Result<Self, String> {
        let client = Client::connect(settings.region.clone())?;
        let identity = client
            .sts_get_caller_identity(&CALLS.identity, Bound::Call)
            .map_err(|error| error.to_string())?;
        registry.check_repository(&settings.images.roles)?;
        registry.check_repository(&settings.images.sandboxd)?;
        Self::build(
            settings,
            registry,
            Some(buildkit),
            client,
            identity,
            DESCRIBE_EVERY,
            LISTED_TIMEOUT,
            TERMINATED_TIMEOUT,
        )
    }

    #[doc(hidden)]
    pub fn for_testing(
        settings: &Settings,
        registry: Registry,
        client: Client,
        account: &str,
        describe_every: Duration,
        listed_timeout: Duration,
        terminated_timeout: Duration,
    ) -> Result<Self, String> {
        let identity = CallerIdentity {
            account: account.to_owned(),
            arn: format!("arn:aws:iam::{account}:root"),
        };
        Self::build(
            settings,
            registry,
            None,
            client,
            identity,
            describe_every,
            listed_timeout,
            terminated_timeout,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared private builder unifying production and test timing parameters"
    )]
    fn build(
        settings: &Settings,
        registry: Registry,
        buildkit: Option<&'e BuildKit>,
        client: Client,
        identity: CallerIdentity,
        describe_every: Duration,
        listed_timeout: Duration,
        terminated_timeout: Duration,
    ) -> Result<Self, String> {
        let Settings {
            region,
            classes,
            images,
            timer,
        } = settings;
        let CallerIdentity { account, arn } = identity;
        let documents = Documents::of_region(region.as_str(), account.clone())?;
        let Timer { group, role_arn } = timer.clone();
        let report = json!({
            "account": account,
            "caller": arn,
            "repositories": {
                "roles": format!("{}/{}", registry.address(), images.roles),
                "sandboxd": format!("{}/{}", registry.address(), images.sandboxd),
            },
            "timer": { "group": group.0, "role_arn": role_arn },
        });
        let reached = Reached::new(client, group, describe_every, terminated_timeout);
        Ok(Self {
            reached,
            buildkit,
            classes: classes.clone(),
            registry,
            images: images.clone(),
            timer_role: role_arn,
            ready: Ready {
                report,
                classes: settings.classes(),
            },
            documents,
            listed_timeout,
        })
    }
}

impl Ec2<'_> {
    /// Connects to AWS in `settings.region` solely for sweeping a run's instances.
    pub fn reach(settings: &Settings) -> Result<Reached, String> {
        let client = Client::connect(settings.region.clone())?;
        let _ = client
            .sts_get_caller_identity(&CALLS.identity, Bound::Call)
            .map_err(|error| error.to_string())?;
        Ok(Reached::new(
            client,
            settings.timer.group.clone(),
            DESCRIBE_EVERY,
            TERMINATED_TIMEOUT,
        ))
    }
}

impl Sweep for Ec2<'_> {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        self.reached.delete(run, ids)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        self.reached.list(run)
    }
}

/// EC2 handle reached solely to list and delete a run's instances ([`Ec2::reach`]).
#[derive(Debug)]
pub struct Reached {
    client: Client,
    group: GroupName,
    describe_every: Duration,
    terminated_timeout: Duration,
}

impl Reached {
    fn new(
        client: Client,
        group: GroupName,
        describe_every: Duration,
        terminated_timeout: Duration,
    ) -> Self {
        Self {
            client,
            group,
            describe_every,
            terminated_timeout,
        }
    }

    #[doc(hidden)]
    pub fn for_testing(
        client: Client,
        group: &str,
        describe_every: Duration,
        terminated_timeout: Duration,
    ) -> Result<Self, String> {
        let group = GroupName::try_from(group.to_owned())?;
        Ok(Self::new(client, group, describe_every, terminated_timeout))
    }
}

impl Provider for Ec2<'_> {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, _run: &RunTag, _phases: &[Vec<Role>]) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }

    fn publish_image(
        &self,
        image: &Image,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        if interrupted() {
            return Err(PublishError::Interrupted);
        }
        let runs = "the envelope's instances run";
        self.registry
            .check_manifest_platform(&self.images.roles, image, &Platform::sandboxd(), runs)
            .map_err(PublishError::Failed)?;
        Ok(ImageRef::from(
            self.registry.reference(&self.images.roles, image),
        ))
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        let Some(buildkit) = self.buildkit else {
            return Err(PublishError::Failed(
                "no BuildKit daemon configured for EC2 provider".to_owned(),
            ));
        };
        let boot = path.with_file_name("ec2-boot");
        let binaries = [(SANDBOXD_IN_IMAGE, path), (BOOT_IN_IMAGE, &*boot)];
        let target = RegistryTarget {
            registry: self.registry.clone(),
            repository: self.images.sandboxd.clone(),
        };
        let reference = buildkit.publish_sandboxd(&binaries, &target, interrupted)?;
        Ok(SandboxdRef::from(reference))
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Private(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        None
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        self.read_console(run, id)
    }
}

impl Creator<PrivateDial, (Created, Admits)> for Ec2<'_> {
    fn create(&self, create: &Create, dial: PrivateDial) -> Result<(Created, Admits), String> {
        self.create_instance(create, dial.gateway)
    }
}
