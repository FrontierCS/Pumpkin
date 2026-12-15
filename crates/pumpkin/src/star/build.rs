//! Image DAG resolution and building for evaluated tasks.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::thread;
use std::time::Duration;

use engine::{
    BuildKit, Building, Built, PendingBuild, Platform, PreparedBuild, Registry, RegistryAddress,
    RegistryTarget, RegistryTargets, TryStarted,
};
use lang::{Declared, ImageUse, Plan, Problems, TargetedPlan};
use placement::Placed;
use runtime::build::{Driver, Request, Service, Start};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::Signal;
use schema::ir::Image;
use stdx::{Context as _, WaitError};

use super::{Assigned, Root};
use crate::bodies::Sources;
use crate::say;

pub(crate) enum BuildMode<'a> {
    Local {
        buildkit: &'a BuildKit,
        containerd: containerd::Client,
        hold: &'a mut dyn engine::Hold,
    },
    Remote {
        buildkit: &'a BuildKit,
        provider_targets: &'a placement::ByProvider<RegistryTarget>,
    },
}

pub(crate) struct BuiltTask {
    pub(crate) placed: Placed,
    pub(crate) sources: Sources,
    pub(crate) images: BTreeSet<Image>,
}

pub(crate) fn build(
    task: Assigned,
    mode: BuildMode<'_>,
) -> Result<Result<BuiltTask, Problems>, String> {
    let Assigned {
        files: root,
        workflow: placed,
        plan,
        sources,
        ..
    } = task;
    let resolved = match mode {
        BuildMode::Local {
            buildkit,
            containerd,
            hold,
        } => Builds::new(&root, buildkit, LocalExport { containerd, hold })
            .resolve(placed, plan.local())?,
        BuildMode::Remote {
            buildkit,
            provider_targets,
        } => {
            let targeted = resolve_targets(&placed, plan, provider_targets)?;
            Builds::new(&root, buildkit, RemoteExport { no_hold: () }).resolve(placed, targeted)?
        }
    };
    Ok(resolved.map(|(placed, images)| BuiltTask {
        placed,
        sources,
        images,
    }))
}

struct WaitingBuild {
    input: Input,
    pending: Box<PendingBuild>,
}

struct Input {
    repository: String,
    stage: String,
}

trait ExportMode {
    type Target;

    fn probe(
        &mut self,
        buildkit: &BuildKit,
        prepared: &PreparedBuild,
        target: &Self::Target,
    ) -> Result<Option<Built>, String>;

    fn try_start(
        &mut self,
        buildkit: &BuildKit,
        prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        target: &Self::Target,
    ) -> Result<TryStarted, WaitError>;

    fn hold_mut(&mut self) -> &mut dyn engine::Hold;
}

struct LocalExport<'a> {
    containerd: containerd::Client,
    hold: &'a mut dyn engine::Hold,
}

impl ExportMode for LocalExport<'_> {
    type Target = ();

    fn probe(
        &mut self,
        buildkit: &BuildKit,
        prepared: &PreparedBuild,
        (): &(),
    ) -> Result<Option<Built>, String> {
        buildkit
            .probe_containerd(prepared, &self.containerd, self.hold, &|| {
                stdx::signal::caught().is_some()
            })
            .map_err(|error| error.to_string())
    }

    fn try_start(
        &mut self,
        buildkit: &BuildKit,
        prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        (): &(),
    ) -> Result<TryStarted, WaitError> {
        buildkit.try_start_prepared_to_containerd(
            prepared,
            contexts,
            self.containerd.clone(),
            self.hold,
            &|| stdx::signal::caught().is_some(),
        )
    }

    fn hold_mut(&mut self) -> &mut dyn engine::Hold {
        self.hold
    }
}

struct RemoteExport {
    no_hold: (),
}

impl ExportMode for RemoteExport {
    type Target = ResolvedTarget;

    fn probe(
        &mut self,
        buildkit: &BuildKit,
        prepared: &PreparedBuild,
        target: &ResolvedTarget,
    ) -> Result<Option<Built>, String> {
        buildkit.probe_registry(prepared, &target.targets)
    }

    fn try_start(
        &mut self,
        buildkit: &BuildKit,
        prepared: PreparedBuild,
        contexts: BTreeMap<String, Built>,
        target: &ResolvedTarget,
    ) -> Result<TryStarted, WaitError> {
        buildkit.try_start_prepared_to_registry(prepared, contexts, target.targets.clone(), &|| {
            stdx::signal::caught().is_some()
        })
    }

    fn hold_mut(&mut self) -> &mut dyn engine::Hold {
        &mut self.no_hold
    }
}

const POLL_FIRST_PAUSE: Duration = Duration::from_millis(1);
const POLL_MAX_PAUSE: Duration = Duration::from_millis(10);

struct Builds<'a, M> {
    root: &'a Root,
    buildkit: &'a BuildKit,
    platform: Platform,
    building: Vec<((usize, String), Building)>,
    said: BTreeSet<String>,
    mode: M,
    images: BTreeSet<Image>,
}

impl<'a, M: ExportMode> Builds<'a, M> {
    fn new(root: &'a Root, buildkit: &'a BuildKit, mode: M) -> Self {
        Self {
            root,
            buildkit,
            platform: Platform::sandboxd(),
            building: Vec::new(),
            said: BTreeSet::new(),
            mode,
            images: BTreeSet::new(),
        }
    }

    fn resolve(
        self,
        placed: Placed,
        plan: Result<TargetedPlan<M::Target>, Problems>,
    ) -> Result<Result<(Placed, BTreeSet<Image>), Problems>, String> {
        let mut pause = POLL_FIRST_PAUSE;
        let result = match plan.and_then(|plan| Driver::schedule(placed, plan, jobs(), self)) {
            Err(problems) => Err(problems),
            Ok(mut driver) => loop {
                if let Some(done) = driver.step()? {
                    break done.map(|placed| (placed, driver.service.images));
                }
                if let Err(error) = driver.service.wait(pause) {
                    driver.service.cancel();
                    return Err(error);
                }
                pause = (pause * 2).min(POLL_MAX_PAUSE);
            },
        };
        if let Some(signal) = stdx::signal::caught() {
            return Err(format!(
                "building the task's images was interrupted by {}",
                signal_name(signal)
            ));
        }
        Ok(result)
    }

    fn wait(&self, pause: Duration) -> Result<(), String> {
        let mut exits: Vec<_> = self
            .building
            .iter()
            .filter_map(|(_, child)| child.exit_descriptor())
            .map(|fd| PollFd::new(fd, PollFlags::IN))
            .collect();
        // Locks and hosts without pidfds still need a timer.
        let timeout = Timespec::try_from(pause).context("setting the build retry interval")?;
        match event::poll(&mut exits, Some(&timeout)) {
            Ok(_) | Err(Errno::INTR) => Ok(()),
            Err(error) => Err(format!("waiting for image builds failed: {error}")),
        }
    }

    fn remember(&mut self, built: &Built) {
        self.images.insert(built.image().clone());
    }
}

impl<M: ExportMode> Service for Builds<'_, M> {
    type Target = M::Target;
    type Prepared = PreparedBuild;
    type Built = Built;
    type Waiting = WaitingBuild;

    fn interrupted(&mut self) -> Option<String> {
        let signal = stdx::signal::caught()?;
        Some(format!("interrupted by {}", signal_name(signal)))
    }

    fn prepare(&mut self, declared: Declared<'_, PreparedBuild>) -> Result<PreparedBuild, String> {
        if let Some(why) = self.interrupted() {
            return Err(why);
        }
        self.root.prepare(&declared, Some(&self.platform))
    }

    fn probe(
        &mut self,
        prepared: &PreparedBuild,
        target: &M::Target,
    ) -> Result<Option<Built>, String> {
        if let Some(why) = self.interrupted() {
            return Err(why);
        }
        let found = self.mode.probe(self.buildkit, prepared, target)?;
        if let Some(built) = &found {
            self.remember(built);
        }
        Ok(found)
    }

    fn start(&mut self, request: Request<'_, Self>) -> Result<Start<Self>, WaitError> {
        if self.interrupted().is_some() {
            return Err(WaitError::Interrupted);
        }
        let index = request.index();
        let (input, attempt) = match request {
            Request::Ready(ready) => {
                let (repository, stage) = image(&ready.declared);
                let contexts = ready
                    .declared
                    .contexts
                    .into_iter()
                    .map(|(name, built)| (name.to_owned(), built.clone()))
                    .collect();
                let attempt =
                    self.mode
                        .try_start(self.buildkit, ready.prepared, contexts, ready.target)?;
                (
                    Input {
                        repository: repository.to_owned(),
                        stage,
                    },
                    attempt,
                )
            }
            Request::Retry(_, waiting) => {
                let attempt = self.buildkit.try_start_pending(
                    *waiting.pending,
                    self.mode.hold_mut(),
                    &|| stdx::signal::caught().is_some(),
                )?;
                (waiting.input, attempt)
            }
        };
        Ok(match attempt {
            TryStarted::Found(built) => {
                self.remember(&built);
                Start::Cached(built)
            }
            TryStarted::Building(started) => {
                let Input {
                    repository, stage, ..
                } = input;
                if self.said.insert(repository.clone()) {
                    say(format_args!("building an image in {repository}"));
                }
                self.building
                    .push(((index, format!("{repository}{stage}")), started));
                Start::Running
            }
            TryStarted::Contended(pending) => Start::Waiting(WaitingBuild { input, pending }),
        })
    }

    fn finish(&mut self) -> Option<(usize, Result<Built, String>)> {
        let ((index, image), built) = engine::try_finish(&mut self.building)?;
        match &built {
            Ok(built) => {
                self.remember(built);
                say(format_args!("built an image in {image}"));
            }
            Err(_) => say(format_args!("the build of an image in {image} failed")),
        }
        Some((index, built))
    }

    fn cancel(&mut self) -> Vec<usize> {
        engine::cancel_all(&mut self.building)
            .into_iter()
            .map(|(index, _)| index)
            .collect()
    }
}

fn signal_name(signal: Signal) -> &'static str {
    match signal {
        Signal::INT => "SIGINT",
        Signal::TERM => "SIGTERM",
        Signal::HUP => "SIGHUP",
        _ => "a signal",
    }
}

struct ResolvedTarget {
    targets: RegistryTargets,
    registries: BTreeMap<RegistryAddress, Registry>,
    cached: Option<RegistryTarget>,
}

fn resolve_targets(
    placed: &placement::Placed,
    plan: Plan,
    provider_targets: &placement::ByProvider<RegistryTarget>,
) -> Result<Result<TargetedPlan<ResolvedTarget>, Problems>, String> {
    let all_registries: BTreeMap<RegistryAddress, Registry> = provider_targets
        .iter()
        .map(|(_, t)| (t.registry.address().clone(), t.registry.clone()))
        .collect();
    let targeted = match plan.with_targets(|uses, downstream: &[&ResolvedTarget]| {
        assign_image_target(placed, provider_targets, &all_registries, uses, downstream)
    }) {
        Ok(Ok(targeted)) => targeted,
        Ok(Err(error)) => return Err(error),
        Err(problems) => return Ok(Err(problems)),
    };
    let mut checked = BTreeSet::new();
    for resolved in targeted.targets() {
        if let Some(target) = &resolved.cached
            && checked.insert((target.registry.address().clone(), target.repository.clone()))
        {
            target.registry.check_repository(&target.repository)?;
        }
    }
    Ok(Ok(targeted))
}

fn assign_image_target(
    placed: &placement::Placed,
    provider_targets: &placement::ByProvider<RegistryTarget>,
    all_registries: &BTreeMap<RegistryAddress, Registry>,
    uses: &[ImageUse],
    downstream: &[&ResolvedTarget],
) -> Result<ResolvedTarget, String> {
    let mut direct = Vec::new();
    let mut registries = BTreeMap::new();
    for image_use in uses {
        if let ImageUse::Role(role_id) = image_use {
            let target = provider_targets.get(&placed.placement(*role_id).provider);
            direct.push(target.clone());
            registries
                .entry(target.registry.address().clone())
                .or_insert_with(|| target.registry.clone());
        }
    }
    for parent in downstream {
        for (address, registry) in &parent.registries {
            registries
                .entry(address.clone())
                .or_insert_with(|| registry.clone());
        }
    }
    let mut iter = direct.into_iter();
    if let Some(primary) = iter.next() {
        return Ok(ResolvedTarget {
            targets: RegistryTargets::new(primary, iter.collect())?,
            registries,
            cached: None,
        });
    }
    let target = if registries.is_empty() {
        pick_cache_target(
            all_registries,
            "an image referenced outside a role or companion",
        )?
    } else {
        pick_cache_target(&registries, "a shared context image")?
    };
    Ok(ResolvedTarget {
        targets: RegistryTargets::single(target.clone()),
        registries,
        cached: Some(target),
    })
}

fn pick_cache_target(
    registries: &BTreeMap<RegistryAddress, Registry>,
    what: &str,
) -> Result<RegistryTarget, String> {
    if let Some(target) = registries.values().find_map(|registry| {
        registry.cache().map(|cache| RegistryTarget {
            registry: registry.clone(),
            repository: cache.clone(),
        })
    }) {
        return Ok(target);
    }
    let named = registries
        .keys()
        .next()
        .map_or_else(|| "a configured registry".to_owned(), |a| format!("`{a}`"));
    Err(format!(
        "building {what} with `[buildkit]` requires a `cache` repository on registry {named}: set \
         `cache = \"...\"` in its `[registries.<name>]` table"
    ))
}

fn image<'d, B>(declared: &Declared<'d, B>) -> (&'d str, String) {
    let recipe = declared.recipe;
    let stage = recipe.target.iter().map(|stage| format!(", stage {stage}"));
    (&recipe.repository, stage.collect())
}

// This machine's, though the builds run on BuildKit, which may be another's: they are its
// processes that wait on BuildKit, and hash and stage what it builds.
fn jobs() -> NonZeroUsize {
    thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}
