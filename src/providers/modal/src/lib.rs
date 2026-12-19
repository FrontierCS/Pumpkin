use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;

use engine::{Platform, Registry, RepositoryName};
use provider::{
    Assets, Console, Create, Creator, ImageRef, Listed, ListenDials, Listened, Listens, Meeting,
    Provider, PublishError, Ready, Reservation, Role, RunTag, SandboxId, SandboxdRef, Sweep,
    Undeleted, Unusable,
};
use schema::ir::{self, GpuModel, Image, Name};
use schema::sandbox::SANDBOXD_PATH;
use schema::workflow::{Class, Offers, StartupSeconds, UsdPerHour};
use serde::{Deserialize, Serialize};
use stdx::Deadline;
use workspace::Workspace;

use crate::assets::Fills;
use crate::create::Sandboxd;
use crate::helper::{
    ConfigFile, Environment, Helper, IMPORT_TIMEOUT, Identity, Profile, Request, Script, installed,
};
use crate::images::Batch;

mod assets;
mod client_part;
mod create;
mod helper;
mod images;
mod sandboxes;

pub use client_part::ClientPart;

#[derive(Debug, Deserialize)]
pub struct Settings {
    /// The profile of Modal's configuration file whose token reaches the workspace.
    profile: Profile,
    /// The absolute path of Modal's configuration file. Absent, Modal reads its own, ~/.modal.toml.
    config: Option<ConfigFile>,
    /// Where Modal imports images from.
    images: Images,
    /// This machine's public IPv4 address, from which alone the sandboxes' tunnels take
    /// connections.
    dials_from: Ipv4Addr,
    /// The classes of sandbox that the provider offers roles, by name.
    classes: BTreeMap<Name, SandboxClass>,
}

pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, _| {
        sandbox.needs.cpu_features.is_empty() && sandbox.needs.cpu_model.is_none()
    }),
    resources: Some(create::resources),
    companions: Some(create::COMPANIONS),
    asset_path: Some(create::asset_held),
};

impl Settings {
    pub fn images(&self) -> &Images {
        &self.images
    }

    pub fn classes(&self) -> BTreeMap<Name, Class> {
        let classes = self.classes.iter();
        classes
            .map(|(name, sandbox)| (name.clone(), sandbox.class.clone()))
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretName(String);

impl SecretName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<SecretName> for String {
    fn from(name: SecretName) -> Self {
        name.0
    }
}

impl TryFrom<String> for SecretName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name.is_empty() || name.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(format!(
                "`{}` is not a Modal secret name: give a non-empty name without whitespace, such \
                 as `pumpkin-registry`",
                name.escape_debug()
            ));
        }
        Ok(Self(name))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Images {
    /// The `[registries.<name>]` that holds them.
    pub registry: Name,
    /// The repository of role images in that registry, such as `pumpkin/roles`.
    pub repository: RepositoryName,
    /// The Modal secret for a private registry.
    pub secret: Option<SecretName>,
}

#[derive(Deserialize, Serialize)]
struct ClassTable {
    /// The GPU, as Modal names it, such as `H100!`, or `A100-80GB:2` for two. A class with a GPU
    /// is offered only to roles that need its GPUs.
    gpu: Option<Gpu>,
    /// The GPU's model, given with `gpu`.
    gpu_model: Option<GpuModel>,
    /// The most CPU that a role placed in the class may need, in thousandths of a CPU.
    cpu_millis: NonZeroU64,
    /// The most memory that a role placed in the class may need, in bytes.
    memory_bytes: NonZeroU64,
    /// How long a sandbox's start may take. A leased runner has as long again to be frozen and
    /// collected once its lease ends.
    startup_seconds: StartupSeconds,
    /// What a sandbox costs. With it, `ls` and a run's summary price the class's sandboxes.
    usd_per_hour: Option<UsdPerHour>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "ClassTable", into = "ClassTable")]
pub struct SandboxClass {
    class: Class,
    gpu: Option<Gpu>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
struct Gpu {
    written: String,
    count: NonZeroU32,
}

impl TryFrom<String> for Gpu {
    type Error = String;

    fn try_from(written: String) -> Result<Self, Self::Error> {
        let count = match written.split_once(':') {
            None => NonZeroU32::MIN,
            Some((_, count)) => count.parse().map_err(|_| {
                format!(
                    "GPU `{}` has the count `{}`, which is not a whole number of GPUs from 1 to \
                     {}: give one, as in `A100-80GB:2`",
                    written.escape_debug(),
                    count.escape_debug(),
                    u32::MAX
                )
            })?,
        };
        Ok(Self { written, count })
    }
}

impl From<Gpu> for String {
    fn from(gpu: Gpu) -> Self {
        gpu.written
    }
}

impl TryFrom<ClassTable> for SandboxClass {
    type Error = String;

    fn try_from(class: ClassTable) -> Result<Self, Self::Error> {
        let ClassTable {
            gpu,
            gpu_model,
            cpu_millis,
            memory_bytes,
            startup_seconds,
            usd_per_hour,
        } = class;
        let offered = match (&gpu, gpu_model) {
            (None, None) => None,
            (Some(gpu), Some(model)) => Some(ir::Gpu {
                count: gpu.count,
                model,
            }),
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "a class names one of `gpu` and `gpu_model`: name both, as `gpu = \"H100!\"` \
                     and `gpu_model = \"NVIDIA H100 80GB HBM3\"`, or neither"
                        .to_owned(),
                );
            }
        };
        let offers = Offers {
            cpu_millis,
            memory_bytes,
            gpu: offered,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: true,
            assets: true,
        };
        let class = Class {
            offers,
            startup_seconds,
            usd_per_hour,
        };
        Ok(Self { class, gpu })
    }
}

impl From<SandboxClass> for ClassTable {
    fn from(sandbox: SandboxClass) -> Self {
        let SandboxClass { class, gpu } = sandbox;
        let Class {
            offers,
            startup_seconds,
            usd_per_hour,
        } = class;
        let Offers {
            cpu_millis,
            memory_bytes,
            gpu: offered,
            cpu_features: _,
            cpu_model: _,
            companions: _,
            assets: _,
        } = offers;
        Self {
            gpu,
            gpu_model: offered.map(|offered| offered.model),
            cpu_millis,
            memory_bytes,
            startup_seconds,
            usd_per_hour,
        }
    }
}

#[derive(Debug)]
pub struct Modal {
    reached: Reached,
    registry: Registry,
    images: Images,
    dials_from: Ipv4Addr,
    classes: BTreeMap<Name, SandboxClass>,
    ready: Ready,
    fills: Fills,
}

#[derive(Serialize)]
#[serde(tag = "runtime", rename = "modal")]
struct Report {
    #[serde(flatten)]
    recorded: Recorded,
    profile: Profile,
    images: ReportedImages,
    repository: String,
    dials_from: Ipv4Addr,
}

#[derive(Serialize)]
struct ReportedImages {
    secret: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Recorded {
    workspace: String,
    environment: Environment,
}

const PROVIDER_DIR: &str = "modal";

impl Modal {
    pub fn connect(
        settings: &Settings,
        registry: Registry,
        workspace: &Workspace,
    ) -> Result<Self, String> {
        let Settings {
            profile,
            config,
            images,
            dials_from,
            classes,
        } = settings;
        if let Some(config) = config {
            config.present(profile)?;
        }
        let script = installed()?;
        let dir = workspace.provider(PROVIDER_DIR);
        let script = Script::new(&script, &dir, profile.clone(), config.clone());
        let Identity {
            workspace,
            environment,
        } = script.identify()?;
        registry.check_repository(&images.repository)?;
        let report = Report {
            recorded: Recorded {
                workspace,
                environment: environment.clone(),
            },
            profile: profile.clone(),
            images: ReportedImages {
                secret: images.secret.clone().map(String::from),
            },
            repository: format!("{}/{}", registry.address(), images.repository),
            dials_from: *dials_from,
        };
        let Ok(report) = serde_json::to_value(report) else {
            unreachable!("a report of strings and an address is always JSON")
        };
        let ready = Ready {
            report,
            classes: settings.classes(),
        };
        Ok(Self {
            reached: Reached {
                helper: Helper {
                    script,
                    environment,
                },
            },
            registry,
            images: images.clone(),
            dials_from: *dials_from,
            classes: classes.clone(),
            ready,
            fills: Fills::in_dir(&dir.join("assets")),
        })
    }

    pub fn reach(
        settings: &Settings,
        config: Option<&Path>,
        workspace: &Workspace,
        recorded: &Recorded,
    ) -> Result<Reached, Unusable> {
        let config = match config {
            Some(config) => {
                Some(ConfigFile::try_from(config.to_owned()).map_err(Unusable::Refused)?)
            }
            None => settings.config.clone(),
        };
        let profile = &settings.profile;
        if let Some(config) = &config {
            config.present(profile).map_err(Unusable::Refused)?;
        }
        let script = installed().map_err(Unusable::Refused)?;
        let dir = workspace.provider(PROVIDER_DIR);
        let script = Script::new(&script, &dir, profile.clone(), config);
        let identity =
            (script.identify_recorded(&recorded.environment)).map_err(Unusable::Unreached)?;
        let workspace = &recorded.workspace;
        if identity.workspace != *workspace {
            return Err(Unusable::Refused(format!(
                "Modal profile `{profile}` reaches workspace `{}`, but the run ran in workspace \
                 `{workspace}`: use a profile for workspace `{workspace}`",
                identity.workspace
            )));
        }
        let environment = &recorded.environment;
        if identity.environment != *environment {
            return Err(Unusable::Refused(format!(
                "Modal profile `{profile}` reaches environment {}, but the run ran in environment \
                 {environment}: restore that environment, or use a profile that reaches it",
                identity.environment
            )));
        }
        let helper = Helper {
            script,
            environment: identity.environment,
        };
        Ok(Reached { helper })
    }
}

impl Sweep for Modal {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        self.reached.delete(run, ids)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        self.reached.list(run)
    }
}

#[derive(Debug)]
pub struct Reached {
    helper: Helper,
}

impl Provider for Modal {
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
        let imported = self.import(&self.push(&[image], interrupted)?, None)?;
        let [imported] = <[String; 1]>::try_from(imported).map_err(|imported| {
            format!(
                "the Modal helper's `import` answered {} ids for one image: expected its id",
                imported.len()
            )
        })?;
        Ok(images::reference(&imported, image))
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        sandboxes::publish_sandboxd(path).map_err(PublishError::from)
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Listen(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        Some(self)
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        self.read_console(run, id)
    }
}

impl Modal {
    fn push(
        &self,
        images: &[&Image],
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Vec<String>, PublishError> {
        let runs = "Modal runs sandboxes on";
        let mut references = Vec::with_capacity(images.len());
        for image in images {
            if interrupted() {
                return Err(PublishError::Interrupted);
            }
            self.registry
                .check_manifest_platform(
                    &self.images.repository,
                    image,
                    &Platform::sandboxd(),
                    runs,
                )
                .map_err(PublishError::Failed)?;
            references.push(self.registry.reference(&self.images.repository, image));
        }
        Ok(references)
    }

    fn import(
        &self,
        references: &[String],
        sandboxd: Option<Sandboxd<'_>>,
    ) -> Result<Vec<String>, String> {
        let request = Request::Import {
            references: references.iter().map(String::as_str).collect(),
            secret: self.images.secret.as_ref().map(SecretName::as_str),
            sandboxd,
        };
        let expected = format!(
            "expected Modal to import `{}` within {} s: an image whose largest layers copy slowly \
             may exceed the registry's pull token lifetime",
            references.join("`, `"),
            IMPORT_TIMEOUT.as_secs()
        );
        let by = Deadline::after(IMPORT_TIMEOUT);
        (self.reached.helper).call_expecting(&request, by, &expected)
    }
}

impl Creator<ListenDials, Listened> for Modal {
    fn create(&self, create: &Create, dials: ListenDials) -> Result<Listened, String> {
        self.create_sandbox(create, &dials)
    }
}

impl Listens for Modal {
    fn publish_companion_images(
        &self,
        images: &[Image],
        sandboxd: &SandboxdRef,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Vec<ImageRef>, PublishError> {
        let sandboxd = Sandboxd::published(sandboxd, vec![SANDBOXD_PATH]);
        let batch = Batch::of(images);
        let pushed = self.push(&batch.distinct().collect::<Vec<_>>(), interrupted)?;
        let imported = self.import(&pushed, Some(sandboxd))?;
        batch.references(imported).map_err(PublishError::from)
    }
}
