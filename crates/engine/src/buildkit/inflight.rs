//! Per-digest singleflight locking and non-blocking start for BuildKit registry builds.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::time::Duration;
use std::{env, thread};

use recipe::Given;
use stdx::{Context as _, WaitError};

use super::{BuildKit, RegistryTargets, lookup_registry_targets};
use crate::Platform;
use crate::build::{
    BuildContext, BuildOutput, Building, Built, ChildGroup, PreparedBuild, Recipe, Scratch,
    Started, given_tags, stage_inputs,
};
use crate::registry::Tag;

const LOCK_FIRST_PAUSE: Duration = Duration::from_millis(1);
const LOCK_MAX_PAUSE: Duration = Duration::from_millis(10);

/// Maximum number of times staging may switch locks when context files change on disk between
/// preparation and staging.
const MAX_DRIFT_RETRIES: usize = 3;

/// A registry build waiting to acquire its per-digest singleflight lock.
#[derive(Debug)]
pub struct PendingBuild {
    prepared: PreparedBuild,
    contexts: BTreeMap<String, Built>,
    targets: RegistryTargets,
    platform: Platform,
    lock_path: PathBuf,
    lock_file: File,
}

/// Outcome of a non-blocking attempt to start a registry build under its per-digest lock.
#[derive(Debug)]
pub enum TryStarted {
    /// Every target already held the tag (checked under the singleflight lock).
    Found(Built),
    /// `buildctl build` is running and holds the singleflight lock until finished or dropped.
    Building(Building),
    /// Another build currently holds the lock for this input digest.
    Contended(Box<PendingBuild>),
}

impl BuildKit {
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
            targets.primary(),
        )))
    }

    /// Starts building `recipe` with `context` and `given` for `platform`, exporting to every
    /// target in `targets` under tag `<input_digest>`. Waits on a per-digest singleflight lock
    /// when another build of the same inputs is in flight, then re-checks the targets before
    /// staging.
    pub fn start_to_registry(
        &self,
        context: &BuildContext,
        recipe: &Recipe,
        given: &Given<&Built>,
        logical_repository: &str,
        targets: &RegistryTargets,
        platform: &Platform,
    ) -> Result<Started, String> {
        self.check_platform_supported(platform)?;
        let prepared = PreparedBuild::prepare(
            context,
            recipe,
            &given_tags(given),
            logical_repository,
            Some(platform),
        )?;
        if let Some(built) = self.probe_registry(&prepared, targets)? {
            return Ok(Started::Found(built));
        }
        let owned_contexts: BTreeMap<String, Built> = given
            .contexts
            .iter()
            .map(|(k, v)| (k.clone(), (*v).clone()))
            .collect();
        let mut attempt = self
            .try_start_prepared_to_registry(prepared, owned_contexts, targets.clone(), &|| false)
            .map_err(|error| error.to_string())?;
        let mut pause = LOCK_FIRST_PAUSE;
        loop {
            match attempt {
                TryStarted::Found(built) => return Ok(Started::Found(built)),
                TryStarted::Building(building) => return Ok(Started::Building(building)),
                TryStarted::Contended(pending) => {
                    thread::sleep(pause);
                    pause = (pause * 2).min(LOCK_MAX_PAUSE);
                    attempt = self
                        .try_start_pending(*pending, &|| false)
                        .map_err(|error| error.to_string())?;
                }
            }
        }
    }

    /// Non-blocking start of a prepared registry build under its per-digest singleflight lock.
    /// Refreshes `prepared` if any parent in `contexts` drifted since [`PreparedBuild::prepare`].
    pub fn try_start_prepared_to_registry(
        &self,
        mut prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        targets: RegistryTargets,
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
            targets,
            platform,
            lock_path,
            lock_file,
        };
        self.try_start_pending(pending, interrupted)
    }

    /// Retries acquiring the singleflight lock for a contended [`PendingBuild`].
    pub fn try_start_pending(
        &self,
        mut pending: PendingBuild,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<TryStarted, WaitError> {
        for attempt in 0..=MAX_DRIFT_RETRIES {
            if !stdx::slots::try_lock(&pending.lock_file, &pending.lock_path, interrupted)? {
                return Ok(TryStarted::Contended(Box::new(pending)));
            }
            // Re-check targets under the lock so a build that waited on an identical in-flight
            // build hits the cache with zero staging or BuildKit work.
            if let Some(found) =
                lookup_registry_targets(&pending.targets, pending.prepared.digest())
                    .map_err(WaitError::Failed)?
            {
                return Ok(TryStarted::Found(Built::in_registry(
                    found,
                    pending.prepared.tag().to_owned(),
                    pending.targets.primary(),
                )));
            }
            let given = pending.prepared.given_built(&pending.contexts);
            let scratch = Scratch::make(&self.dir, &self.staging).map_err(WaitError::Failed)?;
            let staged = match stage_inputs(
                &scratch,
                pending.prepared.inputs,
                &pending.prepared.recipe,
                &given,
                Some(&pending.platform),
            ) {
                Ok(staged) => staged,
                Err(error) => return scratch.remove(Err(error)).map_err(WaitError::Failed),
            };
            if staged.digest != pending.prepared.digest {
                // Context files drifted on disk between preparation and staging: never push the
                // new digest under the old digest's lock. Release the old lock and retry under the
                // new digest's singleflight lock and cache lookup.
                scratch.remove(Ok(())).map_err(WaitError::Failed)?;
                if attempt == MAX_DRIFT_RETRIES {
                    return Err(WaitError::Failed(
                        "build context files kept changing on disk while staging".to_owned(),
                    ));
                }
                pending.prepared.inputs = staged.staged;
                pending.prepared.update_digest(staged.digest);
                let (lock_path, lock_file) = self
                    .open_inflight_lock(pending.prepared.digest())
                    .map_err(WaitError::Failed)?;
                pending.lock_path = lock_path;
                pending.lock_file = lock_file;
                continue;
            }
            match self.launch_staged(
                &scratch,
                &staged,
                &pending.prepared.recipe,
                &given,
                &pending.targets,
                &pending.platform,
            ) {
                Ok(child) => {
                    return Ok(TryStarted::Building(Building {
                        child: ChildGroup::new(child),
                        scratch,
                        recipe: staged.shown,
                        output: BuildOutput::Registry {
                            targets: Box::new(pending.targets),
                            tag: staged.digest,
                            logical_tag: pending.prepared.logical_tag,
                        },
                        _inflight_lock: Some(pending.lock_file),
                    }));
                }
                Err(error) => return scratch.remove(Err(error)).map_err(WaitError::Failed),
            }
        }
        Err(WaitError::Failed(
            "build context files kept changing on disk while staging".to_owned(),
        ))
    }

    fn inflight_dir(&self) -> PathBuf {
        env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(
                || self.dir.join("inflight"),
                |dir| PathBuf::from(dir).join("pumpkin").join("inflight"),
            )
    }

    // Lockfiles are intentionally never unlinked while active to avoid POSIX flock unlink-inode
    // races; 0-byte files in XDG_RUNTIME_DIR tmpfs cost negligible space.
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

fn require_platform(prepared: &PreparedBuild) -> Result<&Platform, String> {
    prepared.platform.as_ref().ok_or_else(|| {
        "BuildKit registry builds require a target platform in `PreparedBuild`".to_owned()
    })
}
