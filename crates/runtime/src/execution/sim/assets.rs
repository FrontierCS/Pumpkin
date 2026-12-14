use provider::simulation::Backend;
use provider::{AssetDigest, Assets, PublishError, PublishedAsset, RunTag};
use schema::ir::{AssetFiles, AssetPath};

use super::{Memory, SimulationFault, World};
use crate::log::AssetPublished;
use crate::sandbox::assets;
use crate::{Signal, Stopped};

impl World<'_> {
    pub(in crate::execution) fn publish(&mut self) -> Result<Vec<AssetPublished>, Stopped> {
        let storage = &*self.storage;
        let (held, logged) = assets::publish(
            &self.run,
            self.placed,
            |_| Some(storage),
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

impl Assets for Memory {
    fn holds(&self, _: &AssetPath) -> Result<(), String> {
        Ok(())
    }

    fn publish_asset(
        &self,
        _: &RunTag,
        digest: &AssetDigest,
        _: &AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError> {
        assert!(!interrupted());
        self.interrupt(SimulationFault::InterruptAsset);
        if interrupted() {
            // A transport can fail before the publisher translates a signal.
            return Err(PublishError::Failed("asset transfer interrupted".into()));
        }
        Ok(PublishedAsset {
            reference: format!("assets/{}", digest.hex()).into(),
            fetched: true,
        })
    }
}
