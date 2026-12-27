use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use aws::{Bound, Cli, Region, RoleArn};
use ec2_boot::{BOOT_IN_IMAGE, SANDBOXD_IN_IMAGE};
use embedded::Embedded;
use engine::{BuildKit, Platform, Registry, RegistryTarget, RepositoryName};
use identity::Documents;
use provider::{
    Assets, Console, ImageRef, Listed, Meeting, Provider, PublishError, Ready, Reservation, Role,
    RunTag, SandboxId, SandboxdRef, Sweep, Undeleted, Unusable,
};
use schema::ir::{self, CpuFlag, CpuModel, Image, Name};
use schema::workflow::{Class, Offers, StartupSeconds, UsdPerHour};
use serde::{Deserialize, Serialize};
use workspace::Workspace;

use crate::iam::CALLS;

pub mod envelope;
mod iam;
pub use iam::{SANDBOX_ROLE, TIMER_ROLE, caller, checker, sandbox, timer};
mod identity;
mod launch;
mod user_data;

const MILLIS_PER_CPU: NonZeroU64 = NonZeroU64::new(ir::MILLIS_PER_CPU).unwrap();

const MIB: NonZeroU64 = NonZeroU64::new(1 << 20).unwrap();

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Settings {
    /// The envelope's AWS region, which every call names.
    region: Region,
    /// The classes of sandbox that the provider offers roles, by name.
    classes: BTreeMap<Name, InstanceClass>,
    /// Where the envelope's images are.
    images: Images,
    /// The sandboxes' timer, which terminates each instance at its run's hard end.
    timer: Timer,
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Images {
    /// The `[registries.<name>]` that holds them.
    pub registry: Name,
    /// The repository of role images, such as `pumpkin/roles`.
    pub roles: RepositoryName,
    /// The repository of `sandboxd` images, such as `pumpkin/sandboxd`.
    pub sandboxd: RepositoryName,
}

pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, companions| {
        sandbox.needs.gpu.is_none() && companions == 0 && sandbox.assets.is_empty()
    }),
    resources: None,
    companions: None,
    asset_path: None,
};

impl Settings {
    pub fn images(&self) -> &Images {
        &self.images
    }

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
                startup_seconds: class.startup_seconds,
                usd_per_hour: class.usd_per_hour,
            };
            (name.clone(), class)
        });
        classes.collect()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct Timer {
    /// The `EventBridge` Scheduler group that holds its schedules.
    group: GroupName,
    /// The ARN of the role that its schedules terminate instances with.
    role_arn: RoleArn,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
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

const STARTUP_SECONDS: StartupSeconds =
    StartupSeconds::new(600 + 300 + 300 + 240 + 180 + 120).unwrap();

fn default_startup_seconds() -> StartupSeconds {
    STARTUP_SECONDS
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct InstanceClass {
    /// The launch template of the class's instances.
    template: TemplateId,
    /// The launch template's version.
    version: NonZeroU64,
    /// The instance's CPU count, all of which the class offers.
    vcpus: NonZeroU64,
    /// The instance's memory in MiB, of which the class keeps some for the instance.
    memory_mib: MemoryMib,
    /// Its CPU's flags. Without it, the class states no flag.
    #[serde(default)]
    cpu_features: BTreeSet<CpuFlag>,
    /// Its CPU's model. A class that states a model is offered only to roles that need it.
    /// Without it, the class states no model.
    cpu_model: Option<CpuModel>,
    /// What an instance costs. With it, `ls` and a run's summary price the class's sandboxes.
    usd_per_hour: Option<UsdPerHour>,
    /// How long an instance's start may take, its images' pulls included. A leased runner has as
    /// long again to be frozen and collected once its lease ends.
    #[serde(default = "default_startup_seconds")]
    startup_seconds: StartupSeconds,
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

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(try_from = "NonZeroU64")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct MemoryMib(NonZeroU64);

impl TryFrom<NonZeroU64> for MemoryMib {
    type Error = String;

    fn try_from(mib: NonZeroU64) -> Result<Self, String> {
        let most = u64::MAX / MIB;
        if mib.get() > most {
            return Err(format!(
                "`memory_mib` is {mib}: give at most {most}, the most MiB whose bytes fit in 64 bits"
            ));
        }
        Ok(Self(mib))
    }
}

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
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct TemplateId(String);

impl TryFrom<String> for TemplateId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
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

#[derive(Debug)]
pub struct Ec2<'e> {
    reached: Reached,
    buildkit: &'e BuildKit,
    classes: BTreeMap<Name, InstanceClass>,
    registry: Registry,
    images: Images,
    timer_role: RoleArn,
    ready: Ready,
    documents: Documents,
    dir: PathBuf,
}

impl<'e> Ec2<'e> {
    pub fn connect(
        settings: &Settings,
        registry: Registry,
        buildkit: &'e BuildKit,
        workspace: &Workspace,
    ) -> Result<Self, String> {
        let dir = workspace.provider("ec2");
        let Settings {
            region,
            classes,
            images,
            timer,
        } = settings;
        let cli = Cli::connect(region.clone())?;
        let Identity { account, arn } = cli.json(&CALLS.identity, &[], Bound::Call)?;
        let documents = Documents::of_region(region.as_str(), account.clone())?;
        registry.check_repository(&images.roles)?;
        registry.check_repository(&images.sandboxd)?;
        let Timer { group, role_arn } = timer.clone();
        let report = Report {
            recorded: Recorded {
                region: region.as_str().to_owned(),
                account,
                timer_group: group.0.clone(),
            },
            caller: arn,
            repositories: Repositories {
                roles: format!("{}/{}", registry.address(), images.roles),
                sandboxd: format!("{}/{}", registry.address(), images.sandboxd),
            },
            timer_role_arn: role_arn.as_str().to_owned(),
        };
        let Ok(report) = serde_json::to_value(report) else {
            unreachable!("a report of strings is always JSON")
        };
        Ok(Self {
            reached: Reached { cli, group },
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
            dir,
        })
    }
}

#[derive(Serialize)]
#[serde(tag = "runtime", rename = "ec2")]
struct Report {
    #[serde(flatten)]
    recorded: Recorded,
    caller: String,
    repositories: Repositories,
    timer_role_arn: String,
}

#[derive(Serialize)]
struct Repositories {
    roles: String,
    sandboxd: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Recorded {
    region: String,
    account: String,
    timer_group: String,
}

impl Ec2<'_> {
    pub fn reach(settings: &Settings, recorded: &Recorded) -> Result<Reached, Unusable> {
        let Recorded {
            region,
            account,
            timer_group: group,
        } = recorded;
        let configured = settings.region.as_str();
        if region != configured {
            return Err(Unusable::Refused(format!(
                "the run ran in EC2 region `{region}`, but the configuration's `region` is \
                 `{configured}`: set it back to `{region}`"
            )));
        }
        let configured = &settings.timer.group.0;
        if group != configured {
            return Err(Unusable::Refused(format!(
                "the run's instance timers are in scheduler group `{group}`, but the \
                 configuration's `timer.group` is `{configured}`: set it back to `{group}`"
            )));
        }
        let cli = Cli::connect(settings.region.clone()).map_err(Unusable::Unreached)?;
        let identity: Identity =
            (cli.json(&CALLS.identity, &[], Bound::Call)).map_err(Unusable::Unreached)?;
        if identity.account != *account {
            return Err(Unusable::Refused(format!(
                "the AWS credentials reach account {}, but the run ran in account {account}: use \
                 credentials for account {account}",
                identity.account
            )));
        }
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

#[derive(Debug)]
pub struct Reached {
    cli: Cli,
    group: GroupName,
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
        let boot = embedded::path(Embedded::Ec2Boot).map_err(|error| {
            PublishError::Failed(format!(
                "each instance boots with the `ec2-boot` that `pumpkin` embeds: {error}"
            ))
        })?;
        let binaries = [(SANDBOXD_IN_IMAGE, path), (BOOT_IN_IMAGE, &*boot)];
        let target = RegistryTarget {
            registry: self.registry.clone(),
            repository: self.images.sandboxd.clone(),
        };
        let reference = self
            .buildkit
            .publish_sandboxd(&binaries, &target, interrupted)?;
        Ok(SandboxdRef::from(reference))
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Private(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        None
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        launch::console(&self.reached, run, id)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Identity {
    account: String,
    arn: String,
}
