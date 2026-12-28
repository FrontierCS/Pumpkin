//! Builders of the same inputs share a lock. After acquiring it, check the cache again
//! in case another builder published the image while we waited.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use schema::ir::Image;
use stdx::{Context as _, WaitError};

use super::{
    BuildKit, RegistryTargets, collect_helpers, local_image_name, local_output_spec,
    lookup_registry_targets, registry_output_spec,
};
use crate::Platform;
use crate::build::{
    BuildOutput, Building, Built, Hold, PreparedBuild, Scratch, building, stage_inputs,
};
use crate::registry::Tag;

// Bound retries when the context changes during staging.
const MAX_DRIFT_RETRIES: usize = 3;

#[derive(Clone, Debug)]
enum ExportTarget {
    Containerd(Arc<containerd::Client>),
    Registry(RegistryTargets),
}

#[derive(Debug)]
pub struct PendingBuild {
    prepared: PreparedBuild,
    contexts: BTreeMap<String, Built>,
    target: ExportTarget,
    platform: Platform,
    lock_path: PathBuf,
    lock_file: File,
}

#[derive(Debug)]
pub enum TryStarted {
    Found(Built),
    /// Holds the input lock until the build finishes or is dropped.
    Building(Building),
    /// Retry with [`BuildKit::try_start_pending`] when another build holds the lock.
    Contended(Box<PendingBuild>),
}

impl BuildKit {
    /// Holds `prepared`'s local containerd image name and returns the image if already present.
    pub fn probe_containerd(
        &self,
        prepared: &PreparedBuild,
        containerd: &containerd::Client,
        hold: &mut dyn Hold,
    ) -> Result<Option<Built>, String> {
        let platform = require_platform(prepared)?;
        self.check_platform_supported(platform)?;
        let name = local_image_name(&prepared.repository, prepared.digest());
        // Hold before inspecting so a concurrent prune spares the image if found.
        hold.hold(&name)?;
        lookup_containerd(containerd, &name, prepared.tag())
    }

    /// Checks whether every target in `targets` already holds `prepared`'s digest tag.
    pub fn probe_registry(
        &self,
        prepared: &PreparedBuild,
        targets: &RegistryTargets,
    ) -> Result<Option<Built>, String> {
        let platform = require_platform(prepared)?;
        self.check_platform_supported(platform)?;
        let Some(found) = lookup_registry_targets(targets, prepared.digest())? else {
            return Ok(None);
        };
        Ok(Some(Built::in_registry(
            found,
            prepared.tag().to_owned(),
            &targets.primary,
        )))
    }

    pub fn try_start_prepared_to_containerd(
        &self,
        prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        containerd: Arc<containerd::Client>,
        hold: &mut dyn Hold,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<TryStarted, WaitError> {
        self.try_start_prepared(
            prepared,
            contexts,
            ExportTarget::Containerd(containerd),
            hold,
            interrupted,
        )
    }

    /// Refreshes `prepared` if any parent in `contexts` drifted since [`PreparedBuild::prepare`].
    pub fn try_start_prepared_to_registry(
        &self,
        prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        targets: RegistryTargets,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<TryStarted, WaitError> {
        self.try_start_prepared(
            prepared,
            contexts,
            ExportTarget::Registry(targets),
            &mut (),
            interrupted,
        )
    }

    fn try_start_prepared(
        &self,
        mut prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        target: ExportTarget,
        hold: &mut dyn Hold,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<TryStarted, WaitError> {
        let platform = require_platform(&prepared)
            .map_err(WaitError::Failed)?
            .clone();
        self.check_platform_supported(&platform)
            .map_err(WaitError::Failed)?;
        if interrupted() {
            return Err(WaitError::Interrupted);
        }
        prepared
            .refresh_for_contexts(&contexts)
            .map_err(WaitError::Failed)?;
        let (lock_path, lock_file) = self
            .open_inflight_lock(prepared.digest())
            .map_err(WaitError::Failed)?;
        let pending = PendingBuild {
            prepared,
            contexts,
            target,
            platform,
            lock_path,
            lock_file,
        };
        self.try_start_pending(pending, hold, interrupted)
    }

    pub fn try_start_pending(
        &self,
        mut pending: PendingBuild,
        hold: &mut dyn Hold,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<TryStarted, WaitError> {
        for attempt in 0..=MAX_DRIFT_RETRIES {
            if !stdx::slots::try_lock(&pending.lock_file, &pending.lock_path, interrupted)? {
                return Ok(TryStarted::Contended(Box::new(pending)));
            }
            if let Some(built) = probe_pending_target(&pending, hold).map_err(WaitError::Failed)? {
                return Ok(TryStarted::Found(built));
            }
            let scratch = Scratch::make(&self.dir, &self.staging).map_err(WaitError::Failed)?;
            let staged = {
                let given = pending.prepared.given_built(&pending.contexts);
                match stage_inputs(
                    &scratch,
                    pending.prepared.inputs,
                    &pending.prepared.recipe,
                    &given,
                    Some(&pending.platform),
                ) {
                    Ok(staged) => staged,
                    Err(error) => return scratch.remove(Err(error)).map_err(WaitError::Failed),
                }
            };
            pending.prepared.inputs = staged.staged;
            if staged.digest != pending.prepared.digest {
                // Publishing the staged image under the original tag would poison the cache.
                scratch.remove(Ok(())).map_err(WaitError::Failed)?;
                if attempt == MAX_DRIFT_RETRIES {
                    return Err(WaitError::Failed(
                        "build context files kept changing on disk while staging".to_owned(),
                    ));
                }
                pending.prepared.update_digest(staged.digest);
                let (lock_path, lock_file) = self
                    .open_inflight_lock(pending.prepared.digest())
                    .map_err(WaitError::Failed)?;
                pending.lock_path = lock_path;
                pending.lock_file = lock_file;
                continue;
            }
            return self.launch_pending(scratch, staged.digest, staged.shown, pending);
        }
        Err(WaitError::Failed(
            "build context files kept changing on disk while staging".to_owned(),
        ))
    }

    fn launch_pending(
        &self,
        scratch: Scratch,
        digest: crate::registry::Tag,
        shown: String,
        pending: PendingBuild,
    ) -> Result<TryStarted, WaitError> {
        let given = pending.prepared.given_built(&pending.contexts);
        let (output_spec, helpers, prefer_local, output) = match pending.target {
            ExportTarget::Containerd(_) => {
                let name = local_image_name(&pending.prepared.repository, &digest);
                let spec = local_output_spec(&name);
                (
                    spec,
                    BTreeMap::new(),
                    true,
                    BuildOutput::Containerd {
                        name,
                        logical_tag: pending.prepared.logical_tag,
                    },
                )
            }
            ExportTarget::Registry(targets) => {
                let spec = registry_output_spec(&targets, &digest);
                let helpers = collect_helpers(&targets, &given);
                (
                    spec,
                    helpers,
                    false,
                    BuildOutput::Registry {
                        targets: Box::new(targets),
                        tag: digest,
                        logical_tag: pending.prepared.logical_tag,
                    },
                )
            }
        };
        let launch = super::LaunchSpec {
            recipe: &pending.prepared.recipe,
            given: &given,
            output_spec: &output_spec,
            helpers: &helpers,
            prefer_local,
            platform: &pending.platform,
        };
        match self.launch_staged(&scratch, &launch) {
            Ok(child) => Ok(TryStarted::Building(building(
                child,
                scratch,
                shown,
                output,
                pending.lock_file,
            ))),
            Err(error) => scratch.remove(Err(error)).map_err(WaitError::Failed),
        }
    }

    fn inflight_dir(&self) -> PathBuf {
        env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(
                || self.dir.join("inflight"),
                |dir| PathBuf::from(dir).join("pumpkin").join("inflight"),
            )
    }

    // Never unlink a lock file. A waiter may still hold the old inode while
    // another builder creates and locks a new file at the same path.
    fn open_inflight_lock(&self, digest: &Tag) -> Result<(PathBuf, File), String> {
        let dir = self.inflight_dir();
        fs::create_dir_all(&dir).context(dir.display())?;
        let path = dir.join(format!("{digest}.lock"));
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .context(path.display())?;
        Ok((path, file))
    }
}

fn lookup_containerd(
    containerd: &containerd::Client,
    name: &str,
    logical_tag: &str,
) -> Result<Option<Built>, String> {
    // BuildKit names an image before it unpacks it, and leaves the name if it is stopped in between:
    // https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/exporter/containerimage/export.go#L310-L331
    let Some(info) = containerd.get_unpacked_image(name)? else {
        return Ok(None);
    };
    let image = Image::try_from(info.digest)?;
    Ok(Some(Built::local(
        image,
        logical_tag.to_owned(),
        name.to_owned(),
    )))
}

fn probe_pending_target(
    pending: &PendingBuild,
    hold: &mut dyn Hold,
) -> Result<Option<Built>, String> {
    match &pending.target {
        ExportTarget::Containerd(containerd) => {
            let name = local_image_name(&pending.prepared.repository, pending.prepared.digest());
            hold.hold(&name)?;
            lookup_containerd(containerd, &name, pending.prepared.tag())
        }
        ExportTarget::Registry(targets) => {
            let Some(found) = lookup_registry_targets(targets, pending.prepared.digest())? else {
                return Ok(None);
            };
            Ok(Some(Built::in_registry(
                found,
                pending.prepared.tag().to_owned(),
                &targets.primary,
            )))
        }
    }
}

fn require_platform(prepared: &PreparedBuild) -> Result<&Platform, String> {
    prepared
        .platform
        .as_ref()
        .ok_or_else(|| "BuildKit builds require a target platform in `PreparedBuild`".to_owned())
}
