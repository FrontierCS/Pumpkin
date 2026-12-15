use std::path::Path;

use aws::{Bound, Cli};
use ec2_boot::{BOOT_IN_IMAGE, SANDBOXD_IN_IMAGE};
use engine::{BuildKit, CredentialHelper, Platform, Registry, RegistryTarget, RepositoryName};
use provider::{
    ImageRef, Meeting, Provider, PublishError, Ready, Reservation, Role, RunTag, SandboxdRef, Sweep,
};
use schema::ir::{Image, Name};
use serde::Deserialize;
use serde_json::json;

use crate::iam::CALLS;
use crate::identity::Documents;
use crate::{Instances, Settings, Timer};

/// Registry name and repositories holding role and `sandboxd` images.
#[derive(Clone, Debug, Deserialize)]
pub struct Images {
    pub registry: Name,
    pub roles: RepositoryName,
    pub sandboxd: RepositoryName,
}

/// Connected EC2 sandbox provider with bounded AWS, registry, and BuildKit calls.
#[derive(Debug)]
pub struct Ec2<'e> {
    instances: Instances,
    buildkit: &'e BuildKit,
    registry: Registry,
    images: Images,
    ready: Ready,
}

impl Settings {
    pub fn images(&self) -> &Images {
        &self.images
    }

    pub fn instances(
        &self,
        account: String,
        credential_helper: Option<&CredentialHelper>,
    ) -> Result<Instances, String> {
        let documents = Documents::of_region(self.region.as_str(), account)?;
        Ok(self.commands(documents, credential_helper.map(ToString::to_string)))
    }
}

impl<'e> Ec2<'e> {
    /// Verifies AWS credentials and both image repositories and returns a ready provider.
    pub fn connect(
        settings: &Settings,
        registry: Registry,
        buildkit: &'e BuildKit,
    ) -> Result<Self, String> {
        let Settings {
            region,
            classes: _,
            images,
            timer,
        } = settings;
        let cli = Cli::connect_bounded(region.clone(), Bound::Interruptible)?;
        let Identity { account, arn } = cli.json(&CALLS.identity, &[], Bound::Interruptible)?;
        let instances = settings.instances(account.clone(), registry.credential_helper())?;
        registry.check_repository(&images.roles)?;
        registry.check_repository(&images.sandboxd)?;
        let Timer { group, role_arn } = timer;
        let report = json!({
            "runtime": "ec2",
            "region": region,
            "account": account,
            "caller": arn,
            "repositories": {
                "roles": format!("{}/{}", registry.address(), images.roles),
                "sandboxd": format!("{}/{}", registry.address(), images.sandboxd),
            },
            "timer": { "group": group.0, "role_arn": role_arn },
        });
        Ok(Self {
            instances,
            buildkit,
            registry,
            images: images.clone(),
            ready: Ready {
                report,
                classes: settings.classes(),
            },
        })
    }
}

impl Ec2<'_> {
    pub fn reach(
        settings: &Settings,
        account: &str,
        region: &str,
        group: &str,
    ) -> Result<impl Sweep + use<>, String> {
        if region != settings.region.as_str() || group != settings.timer.group.0 {
            return Err(
                "the EC2 region or scheduler group differs from the run's: restore the \
                        original configuration"
                    .into(),
            );
        }
        let cli = Cli::connect(settings.region.clone())?;
        let identity: Identity = cli.json(&CALLS.identity, &[], Bound::Call)?;
        if identity.account != account {
            return Err(
                "the AWS credentials reach a different account: use the run's AWS account".into(),
            );
        }
        Ok(provider::command::reaper(settings.reached()))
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
        let boot = path.with_file_name("ec2-boot");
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

    fn assets(&self) -> Option<&dyn provider::Assets> {
        Some(self)
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Private(&self.instances)
    }
}

impl provider::Assets for Ec2<'_> {
    fn holds(&self, path: &schema::ir::AssetPath) -> Result<(), String> {
        ec2_boot::asset::asset_path(path)
    }

    fn publish_asset<'a>(
        &'a self,
        digest: &provider::AssetDigest,
        files: &'a schema::ir::AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<provider::Publication<'a>, PublishError> {
        let tag = engine::Tag::try_from(format!("asset-v1-{}", digest.hex()))?;
        let target = RegistryTarget {
            registry: self.registry.clone(),
            repository: self.images.roles.clone(),
        };
        let mut fetched = false;
        let image = self
            .buildkit
            .publish_payload(&tag, &target, interrupted, |out| {
                fetched = true;
                let tls = tls::Client::web_pki();
                let download = provider::Download::new(&tls, interrupted);
                ec2_boot::asset::pack(files, out, |file, out| download.fetch(file, out))
            })?;
        Ok(provider::Publication::Ready(crate::published_asset(
            digest, &image, fetched,
        )))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Identity {
    account: String,
    arn: String,
}
