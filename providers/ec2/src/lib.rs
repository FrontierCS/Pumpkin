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

use aws::{Region, RoleArn};
use identity::Documents;
use schema::ir::{self, CpuFlag, CpuModel, Name};
use schema::workflow::{Class, Offers, UsdPerHour};
use serde::Deserialize;

#[cfg(all(target_os = "linux", feature = "live"))]
pub mod envelope;
pub mod iam;
mod identity;
mod launch;
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
mod user_data;

#[cfg(all(target_os = "linux", feature = "live"))]
pub use linux::{Ec2, Images};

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
    #[cfg(all(target_os = "linux", feature = "live"))]
    images: Images,
    timer: Timer,
}

pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, companions| {
        sandbox.needs.gpu.is_none() && companions == 0
    }),
    resources: None,
    companions: None,
    asset_path: Some(ec2_boot::asset::asset_path),
};

pub fn published_asset(
    digest: &provider::AssetDigest,
    image: &schema::ir::Image,
    fetched: bool,
) -> provider::PublishedAsset {
    provider::PublishedAsset {
        reference: format!("{digest}@{image}").into(),
        fetched,
    }
}

impl Settings {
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
                assets: true,
                trusted: false,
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
        if !(1..=64).contains(&name.len()) || !name.bytes().all(allowed) {
            return Err(format!(
                "`{}` is not a schedule group's name: use one such as `pumpkin`, of 1 to 64 \
                 ASCII letters, digits, `-`, `_` and `.`",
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
        // Rejects `,` and `=` so IDs cannot inject `--launch-template` shorthand fields.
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

/// The sandbox commands for a configured envelope and the account identified by STS.
#[derive(Debug)]
pub struct Instances {
    reached: Reached,
    classes: BTreeMap<Name, InstanceClass>,
    timer_role: RoleArn,
    documents: Documents,
    credential_helper: Option<String>,
}

impl Settings {
    #[cfg(any(
        feature = "simulation",
        not(all(target_os = "linux", feature = "live"))
    ))]
    pub fn simulated(&self, account: String, verify: fn(&[u8], &[u8]) -> bool) -> Instances {
        self.commands(
            Documents::new(self.region.as_str().to_owned(), account, verify),
            None,
        )
    }

    fn commands(&self, documents: Documents, credential_helper: Option<String>) -> Instances {
        Instances {
            reached: self.reached(),
            classes: self.classes.clone(),
            timer_role: self.timer.role_arn.clone(),
            documents,
            credential_helper,
        }
    }

    fn reached(&self) -> Reached {
        Reached {
            region: self.region.clone(),
            group: self.timer.group.clone(),
        }
    }
}

/// EC2 region and scheduler group used when sweeping a run's instances.
#[derive(Debug)]
struct Reached {
    region: Region,
    group: GroupName,
}
