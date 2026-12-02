//! The EC2 provider: a sandbox for a role as a container on an EC2 instance of its own.
//!
//! [`Ec2::connect`] reaches the [envelope](#the-envelope) before anything starts.
//! It keeps to a run's own instances by the tag that carries its run.
//!
//! # The envelope
//!
//! The operator makes the envelope on AWS, once, with an administrator's credentials: the
//! sandboxes' security group and instance profile, an image repository for each kind of image a
//! sandbox pulls, a launch template for each instance class, which fixes its AMI and instance
//! type, and the sandboxes' timer, a schedule group and a role that terminates their instances
//! (`Timer`). What it made is the provider's [`Settings`].
//!
//! The provider relies on the envelope, and checks none of this on AWS: each launch template, at
//! the version the settings name, boots an AMI for `x86_64`, the only architecture `sandboxd` is
//! built for, which runs cloud-init and systemd, as AL2023 does, and holds Docker, ECR's
//! credential helper, nftables and curl, as the instance's boot installs none; has each network
//! interface and EBS volume of its instances deleted when the instance is terminated, so that a
//! sandbox is freed with its instance; and launches an instance type built on the Nitro System,
//! the only kind whose latest serial console EC2 reads ([`Provider::console`]). A template's
//! metadata options don't matter: each launch sets its own.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use aws::{Bound, Cli, Region, Repository, RepositoryName, RoleArn};
use engine::{Platform, Pusher};
use identity::Documents;
use provider::{
    Admits, Assets, Console, Create, Created, Creator, ImageRef, Listed, Meeting, Provider,
    PublishError, Ready, Reservation, Role, RunTag, SandboxId, SandboxdRef, Sweep, Undeleted,
};
use schema::ec2_boot::{BOOT_IN_IMAGE, SANDBOXD_IN_IMAGE};
use schema::ir::{self, CpuFlag, CpuModel, Image, Name};
use schema::sandbox::PrivateDial;
use schema::workflow::{Class, Offers, UsdPerHour};
use serde::Deserialize;
use serde_json::json;

use crate::iam::{CALLS, ECR};

pub mod envelope;
pub mod iam;
mod identity;
mod launch;
mod user_data;

/// The most seconds a sandbox's start takes, as a class's [`Class::startup_seconds`] declares it
/// unless its settings give another (`InstanceClass::startup_seconds`): the shares of the launch,
/// the boot, and Docker's start and the images' pulls, then the container's create and start,
/// and its `sandboxd`'s dial and set-up. The boot's steps are bounded by the create's deadline
/// alone, so a start asked with less than this ahead is still tried.
const STARTUP_SECONDS: NonZeroU64 = NonZeroU64::new(600 + 300 + 300 + 240 + 180 + 120).unwrap();

const MILLIS_PER_CPU: NonZeroU64 = NonZeroU64::new(ir::MILLIS_PER_CPU).unwrap();

const MIB: NonZeroU64 = NonZeroU64::new(1 << 20).unwrap();

/// The envelope's settings, which only deserialization makes, from a table such as this, in TOML,
/// which must name each key but those a class may leave out (`InstanceClass`):
///
/// ```toml
/// region = "us-west-1"
/// repositories = { roles = "pumpkin/roles", sandboxd = "pumpkin/sandboxd" }
/// timer = { group = "pumpkin", role_arn = "arn:aws:iam::123456789012:role/pumpkin-timer" }
/// classes.cpu = { template = "lt-0123456789abcdef0", version = 1, vcpus = 8, memory_mib = 8192 }
/// ```
// Without `deny_unknown_fields`, so that a reader of settings may ignore a key that a later
// version adds. A reader that refuses such a key finds it through `serde_ignored`.
#[derive(Debug, Deserialize)]
pub struct Settings {
    /// The region of the envelope, which every call to AWS names.
    region: Region,
    classes: BTreeMap<Name, InstanceClass>,
    repositories: Repositories<RepositoryName>,
    timer: Timer,
}

pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, companions| {
        sandbox.needs.gpu.is_none() && companions == 0 && sandbox.assets.is_empty()
    }),
    companions: None,
    asset_path: None,
};

impl Settings {
    /// The classes of sandbox that the envelope offers, by name, which [`Provider::ready`] gives
    /// once [`Ec2::connect`] has reached it.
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

/// The sandboxes' timer, which ends each instance soon after its hard end, outside its guest,
/// so also one whose guest hangs: the schedule group, and the role that each schedule's target runs
/// with, which `EventBridge` Scheduler assumes, and which may terminate run instances.
// Without `deny_unknown_fields`, as `Settings`.
#[derive(Clone, Debug, Deserialize)]
struct Timer {
    group: GroupName,
    role_arn: RoleArn,
}

/// The name of an `EventBridge` Scheduler schedule group, such as `pumpkin`, in Scheduler's
/// grammar of names.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct GroupName(String);

impl TryFrom<String> for GroupName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        // Scheduler's grammar: 1 to 64 of ASCII letters, digits, `-`, `_` and `.`:
        // https://github.com/boto/botocore/blob/45d5dde95e31f22f0ffeea5a790ea2ea79d1035c/botocore/data/scheduler/2021-06-30/service-2.json#L1134-L1139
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

/// The envelope's image repositories, one for each kind of image a sandbox pulls, each as a `T`.
// Without `deny_unknown_fields`, as `Settings`.
#[derive(Debug, Deserialize)]
struct Repositories<T> {
    /// The roles' images.
    roles: T,
    /// The images that each hold a static `sandboxd`.
    sandboxd: T,
}

/// An instance class, as the envelope made it: its launch template, at the version that each
/// create launches; its instance type's CPUs and memory, in MiB; its CPU's flags and model, as
/// `/proc/cpuinfo` names them; the price that the operator says an instance costs; and the most
/// seconds an instance's start takes. Without `cpu_features`, it states no flag, without
/// `cpu_model`, no model, without `usd_per_hour`, no price, and without `startup_seconds`,
/// [`STARTUP_SECONDS`].
// Without `deny_unknown_fields`, as `Settings`.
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
    // A class whose roles' images take longer to pull than the default allows, at the instance's
    // disk's throughput, needs a longer start.
    startup_seconds: Option<NonZeroU64>,
}

impl InstanceClass {
    /// The most a role may have of the class's instance type: thousandths of a CPU, all of its
    /// CPUs, since Docker refuses a limit over the CPUs it sees, and none is kept for the
    /// instance, as a CPU limit only throttles; and bytes of memory, all of its memory but what
    /// the instance keeps for itself ([`reserved_mib`]).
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

/// An instance type's memory in MiB, few enough that its bytes fit in a `u64`, so that no
/// arithmetic on it overflows.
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

/// The memory, in MiB, that an instance with `memory_mib` keeps for itself, out of a role's
/// reach, for its kernel, its operating system and its Docker.
// An instance type's nominal memory is more than its kernel reports, and the kernel, the
// operating system and Docker keep some of what it reports, a share that shrinks as memory
// grows: the tiers leave them that, with room to spare.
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

/// The ID of an EC2 launch template, such as `lt-0123456789abcdef0`: `lt-` and 17 lowercase
/// hexadecimal digits.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct TemplateId(String);

impl TryFrom<String> for TemplateId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        // The check keeps a `,` or `=` out of `--launch-template`'s shorthand. EC2 describes a
        // launch template's ID in this form:
        // https://github.com/aws/aws-cli/blob/1e29ade904104db39b204e32edb566b008140f23/awscli/examples/ec2/describe-launch-templates.rst#L21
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

/// The EC2 envelope, reached, which every sandbox of the provider's runs in, and the operator's
/// Docker engine, which holds what they pull until it is pushed.
///
/// Each command it runs is killed, and each wait gives up, so that [`connect`](Self::connect) and
/// each [`Provider`] call return within a bound: a create's `aws` commands at its deadline
/// ([`Create::by`]), which bounds too its wait for the run's list to find the instance, which gives
/// up 200 s after the launch; a delete's wait for its instances to be terminated 10 min after the
/// terminations; any other `aws` command as [`aws::Bound::Call`] bounds it; and a publish's
/// `docker` commands as [`engine::Engine`] bounds them.
#[derive(Debug)]
pub struct Ec2<'e> {
    reached: Reached,
    pusher: Pusher<'e>,
    classes: BTreeMap<Name, InstanceClass>,
    repositories: Repositories<Repository>,
    /// The timer's role, which each instance's schedule runs with.
    timer_role: RoleArn,
    ready: Ready,
    /// The identity documents of the envelope's instances, which admit their sandboxes.
    documents: Documents,
    dir: PathBuf,
}

impl<'e> Ec2<'e> {
    /// Reaches the envelope that `settings` name, with `pusher`, the Docker engine that the
    /// provider publishes from, once AWS answers to the command line's credentials and describes
    /// the repositories. It writes in `dir`,
    /// made once a launch needs it, each launch's user data, while `aws` reads it. It fails if AWS
    /// describes no repository that the settings name, or the region is one that the provider
    /// holds no key of AWS's for.
    pub fn connect(settings: &Settings, pusher: Pusher<'e>, dir: &Path) -> Result<Self, String> {
        let Settings {
            region,
            classes,
            repositories,
            timer,
        } = settings;
        let cli = Cli::connect(region.clone())?;
        let Identity { account, arn } = cli.json(&CALLS.identity, &[], Bound::Call)?;
        // The instances are launched in the caller's account, which their documents name.
        let documents = Documents::of_region(region.as_str(), account.clone())?;
        let repositories = described_repositories(&cli, repositories)?;
        let Timer { group, role_arn } = timer.clone();
        let report = json!({
            "account": account,
            "caller": arn,
            "repositories": {
                "roles": repositories.roles.uri(),
                "sandboxd": repositories.sandboxd.uri(),
            },
            "timer": { "group": group.0, "role_arn": role_arn },
        });
        Ok(Self {
            reached: Reached { cli, group },
            pusher,
            classes: classes.clone(),
            repositories,
            timer_role: role_arn,
            ready: Ready {
                report,
                classes: settings.classes(),
            },
            documents,
            dir: dir.to_owned(),
        })
    }
}

impl Ec2<'_> {
    /// Reaches the envelope that `settings` name for a sweep of a run's instances alone: nothing
    /// of the envelope is checked, only that AWS answers to the command line's credentials, in
    /// the settings' region, as [`connect`](Self::connect) has it answer.
    pub fn reach(settings: &Settings) -> Result<Reached, String> {
        let cli = Cli::connect(settings.region.clone())?;
        let Identity { .. } = cli.json(&CALLS.identity, &[], Bound::Call)?;
        let group = settings.timer.group.clone();
        Ok(Reached { cli, group })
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

/// An envelope that its settings name, reached for a sweep of a run's instances alone
/// ([`Ec2::reach`]): it lists and deletes them as [`Ec2`] does, and bounds its calls alike.
#[derive(Debug)]
pub struct Reached {
    cli: Cli,
    /// The timer's schedule group, whose schedule of an instance a delete deletes with it.
    group: GroupName,
}

impl Provider for Ec2<'_> {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    // Each sandbox is an instance of its own, which no other run shares, so a run holds nothing
    // beforehand: a create that EC2 has no capacity for fails.
    fn reserve(&self, _run: &RunTag, _phases: &[Vec<Role>]) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }

    /// Publishes `image`, a role's, as [`Provider::publish_image`] asks: the engine must have it,
    /// as the digest of a manifest for the instances' platform, which is checked before any call
    /// to AWS; and it is named as it is in the roles' repository ([`aws::Repository::reference`]).
    fn publish_image(
        &self,
        image: &Image,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        // The instances', whose AMIs are all for `sandboxd`'s architecture, as the envelope has it.
        let runs = "the envelope's instances run";
        (self.pusher.engine()).check_platform(image, &Platform::sandboxd(), runs, interrupted)?;
        let (cli, repository) = (&self.reached.cli, &self.repositories.roles);
        cli.publish(&self.pusher, repository, &[image], interrupted)?;
        Ok(ImageRef::from(repository.reference(image)))
    }

    /// Publishes the static `sandboxd` at `path`, as [`Provider::publish_sandboxd`] asks, with
    /// the static `ec2-boot` beside it, as `cargo xtask sandboxd` builds them: in the image that
    /// the engine loads ([`engine::Engine::load_sandboxd`]), which the same pair always gives,
    /// named as it is in `sandboxd`'s repository ([`aws::Repository::reference`]).
    fn publish_sandboxd(
        &self,
        path: &Path,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        let boot = path.with_file_name("ec2-boot");
        let binaries = [(SANDBOXD_IN_IMAGE, path), (BOOT_IN_IMAGE, &*boot)];
        let image = self.pusher.engine().load_sandboxd(&binaries, interrupted)?;
        let (cli, repository) = (&self.reached.cli, &self.repositories.sandboxd);
        cli.publish(&self.pusher, repository, &[&image], interrupted)?;
        Ok(SandboxdRef::from(repository.reference(&image)))
    }

    // An instance reaches the gateway's host only on the envelope's network.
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

/// What `aws sts get-caller-identity` prints, which a call answers if the credentials work: the
/// account that they are in, and whose they are, as an ARN.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Identity {
    account: String,
    arn: String,
}

fn described_repositories(
    cli: &Cli,
    repositories: &Repositories<RepositoryName>,
) -> Result<Repositories<Repository>, String> {
    let Repositories { roles, sandboxd } = repositories;
    let [roles, sandboxd] = cli.repositories(&ECR, [roles, sandboxd])?;
    Ok(Repositories {
        roles: roles?,
        sandboxd: sandboxd?,
    })
}
