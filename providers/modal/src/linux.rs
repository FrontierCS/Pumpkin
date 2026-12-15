use std::fs;
use std::path::Path;
use std::time::Duration;

use engine::{Platform, Registry, RepositoryName};
use provider::{
    Assets, CompanionImages, ImageRef, Meeting, Provider, PublishError, Ready, Reservation, Role,
    RunTag, SandboxdRef, Sweep,
};
use schema::ir::{Image, Name, Sha256Digest};
use schema::sandbox::SANDBOXD_PATH;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;

use crate::assets::Fills;
use crate::create::Sandboxd;
use crate::helper::{ConfigFile, Environment, Helper, Request, Script};
use crate::images::Batch;
use crate::{Commands, Settings, images};

// Modal pulls the images and builds them within the call, with a role that it assumes through
// STS's `AssumeRoleWithWebIdentity`. It asks for no `DurationSeconds`, so the credentials last
// STS's default of 3600 s, whatever the role allows:
// https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRoleWithWebIdentity.html
// A copy that outlasts them fails. So an import that hasn't ended by then never will. Modal goes
// on with a build whose call was killed, and a later import of the same image waits for that
// build.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(3600);

/// The name of a Modal secret.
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

/// Where Modal imports the provider's images from.
// Without `deny_unknown_fields`, as `Settings`.
#[derive(Clone, Debug, Deserialize)]
pub struct Images {
    pub registry: Name,
    pub repository: RepositoryName,
    pub secret: Option<SecretName>,
}

/// A Modal workspace and its image repository.
#[derive(Debug)]
pub struct Modal {
    pub(super) commands: Commands,
    registry: Registry,
    images: Images,
    ready: Ready,
    pub(super) fills: Fills,
}

/// The identity needed to reopen a run's inventory. Older reports
/// recorded only the workspace, so only an omitted environment is valid there.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub struct Report {
    workspace: String,
    #[serde(default, deserialize_with = "recorded")]
    environment: Option<Environment>,
}

fn recorded<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Environment>, D::Error> {
    Environment::deserialize(input).map(Some)
}

impl Modal {
    /// Reaches the workspace that `settings`' profile reaches, through the helper at `script`,
    /// whose lock is beside it, and checks the settings' repository in `registry`.
    pub fn connect(
        settings: &Settings,
        registry: Registry,
        script: &Path,
        dir: &Path,
    ) -> Result<Self, String> {
        let script = Script::new(settings, script, dir, None);
        let identity = script.identify(None)?;
        let images = &settings.images;
        registry.check_repository(&images.repository)?;
        let ready = Ready {
            report: json!({
                "runtime": "modal",
                "profile": settings.profile,
                "workspace": identity.workspace,
                "environment": identity.environment,
                "images": { "secret": images.secret },
                "repository": format!("{}/{}", registry.address(), images.repository),
                "dials_from": settings.dials_from,
            }),
            classes: settings.classes(),
        };
        Ok(Self {
            commands: settings.bind(Helper {
                script,
                environment: identity.environment,
            }),
            registry,
            images: images.clone(),
            ready,
            fills: Fills::in_dir(&dir.join("assets")),
        })
    }

    /// Reopen the recorded environment even if the profile now defaults to another one.
    pub fn reach(
        settings: &Settings,
        config: Option<&Path>,
        script: &Path,
        dir: &Path,
        report: Report,
    ) -> Result<impl Sweep + use<>, String> {
        let config = config
            .map(|path| ConfigFile::try_from(path.to_owned()))
            .transpose()?;
        let script = Script::new(settings, script, dir, config);
        let identity = script.identify(report.environment.as_ref())?;
        if identity.workspace != report.workspace {
            return Err(
                "the Modal profile does not reach the run's recorded workspace: use a \
                        profile for that workspace"
                    .into(),
            );
        }
        if report
            .environment
            .is_some_and(|recorded| recorded != identity.environment)
        {
            return Err("the Modal profile does not reach the run's recorded environment".into());
        }
        Ok(provider::command::reaper(Helper {
            script,
            environment: identity.environment,
        }))
    }
}

impl Provider for Modal {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    // Modal allocates resources per sandbox at creation.
    fn reserve(&self, _run: &RunTag, _phases: &[Vec<Role>]) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }

    /// Publishes `image`, a role's, as [`Provider::publish_image`] asks: verifies it is in the
    /// repository for `sandboxd`'s platform, then has Modal import it from there by its digest,
    /// without its entrypoint. Its reference is its id in Modal and the digest, `im-…@sha256:…`.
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
        publish_sandboxd(path).map_err(PublishError::from)
    }

    // A sandbox's only way in is its tunnel, where the gateway dials it.
    fn meeting(&self) -> Meeting<'_> {
        Meeting::Listen {
            service: &self.commands,
            companions: Some(self),
        }
    }

    fn assets(&self) -> Option<&dyn Assets> {
        Some(self)
    }
}

impl Modal {
    /// Verifies each of `images`, which are distinct, in the repository for `sandboxd`'s platform
    /// and returns their digest references in order.
    fn push(
        &self,
        images: &[&Image],
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Vec<String>, PublishError> {
        // Modal runs `sandboxd`'s platform alone.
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

    /// Has Modal import the image at each of `references`, which [`push`](Self::push) gave, with
    /// `sandboxd` built in if given. Returns what the helper answers: their ids in Modal, in the
    /// order of `references`.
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
        self.commands
            .helper
            .call(&request, by, &expected, &|| false)
    }
}

impl CompanionImages for Modal {
    // Modal must finish building the companion images before the sandbox can start.
    fn publish_companion_images(
        &self,
        images: &[Image],
        sandboxd: &SandboxdRef,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Vec<ImageRef>, PublishError> {
        let sandboxd = Sandboxd::published(sandboxd, vec![SANDBOXD_PATH])?;
        let batch = Batch::of(images);
        let pushed = self.push(&batch.distinct().collect::<Vec<_>>(), interrupted)?;
        let imported = self.import(&pushed, Some(sandboxd))?;
        batch.references(imported).map_err(PublishError::from)
    }
}

/// Publishes the static `sandboxd` at `path`, as `provider::Provider::publish_sandboxd` asks: as
/// its path and its SHA-256, so that a create attaches it from this machine only while the file
/// is the one published, which nothing else needs.
fn publish_sandboxd(path: &Path) -> Result<SandboxdRef, String> {
    let Some(shown) = path.to_str().filter(|_| path.is_absolute()) else {
        return Err(format!(
            "the sandboxd {} isn't at an absolute path of UTF-8: give one, as Modal's SDK \
             attaches a file by such a path",
            path.display()
        ));
    };
    let bytes = fs::read(path)
        .map_err(|error| format!("the sandboxd {shown} can't be read: {error}: give a file"))?;
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&bytes)));
    Ok(SandboxdRef::from(format!(
        "{shown}@{}",
        String::from(digest)
    )))
}
