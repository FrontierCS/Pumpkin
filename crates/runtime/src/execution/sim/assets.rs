use provider::simulation::Backend;
use provider::{AssetDigest, Assets, Publication, PublishError, PublishedAsset};
use schema::ir::{AssetFiles, AssetPath};

use super::{SimulationFault, World};
use crate::log::AssetPublished;
use crate::sandbox::assets;
use crate::{Signal, Stopped};

impl World<'_> {
    pub(super) fn publish(&mut self) -> Result<Vec<AssetPublished>, Stopped> {
        let storage = &*self.storage;
        let (held, logged) = assets::publish(
            self.placed,
            |_| Some(&*self),
            |_, _| {
                Err(Stopped::Failed(
                    "simulated storage never launches sandboxes".into(),
                ))
            },
            || storage.clock.now(),
            || storage.interrupted.get().then_some(Signal::Term),
        )?;
        self.assets = held;
        self.images = Some(crate::sandbox::images(
            self.placed,
            || storage.interrupted.get().then_some(Signal::Term),
            |_, image, _| {
                let result = match self.provider.backend() {
                    Backend::Local(_) => Ok(image.as_str().to_owned().into()),
                    Backend::Private { peer, .. } => peer.publish_image(image),
                    Backend::Tunnel { peer, .. } => peer.publish_image(image),
                };
                result.map_err(PublishError::Failed)
            },
        )?);
        self.replan()?;
        Ok(logged)
    }
}

impl Assets for World<'_> {
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        self.provider
            .assets()
            .map_or(Ok(()), |assets| assets.holds(path))
    }

    fn publish_asset<'a>(
        &'a self,
        digest: &AssetDigest,
        files: &'a AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Publication<'a>, PublishError> {
        assert!(!interrupted());
        if let Some(provider) = self.provider.assets() {
            return provider.publish_asset(digest, files, &|| {
                self.storage.interrupt(SimulationFault::InterruptAsset);
                interrupted()
            });
        }
        self.storage.interrupt(SimulationFault::InterruptAsset);
        if interrupted() {
            // A transport can fail before the publisher translates a signal.
            return Err(PublishError::Failed("asset transfer interrupted".into()));
        }
        Ok(Publication::Ready(PublishedAsset {
            reference: format!("assets/{}", digest.hex()).into(),
            fetched: true,
        }))
    }
}
