//! Image DAG resolution and building for evaluated tasks.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::thread;
use std::time::Duration;

use engine::{
    Building, Built, Engine, PendingBuild, Platform, PreparedBuild, Registry, RegistryAddress,
    RegistryTarget, RegistryTargets, Started, TryStarted,
};
use lang::{Declared, ImageUse, Plan, Problems, ReadyBuild, Resolver, TargetedPlan};
use rustix::process::Signal;
use stdx::WaitError;

use super::{Library, Root, Tags, TaskImages};
use crate::bodies::Sources;
use crate::say;

pub(crate) enum BuildMode<'a> {
    Docker {
        engine: &'a Engine,
        hold: &'a mut dyn engine::Hold,
    },
    BuildKit {
        buildkit: &'a engine::BuildKit,
        provider_targets: &'a placement::ByProvider<RegistryTarget>,
    },
}

impl TaskImages<'_> {
    /// Keeps the role assignments made before the build. Fails if the built workflow's
    /// placement requirements changed.
    pub(crate) fn build(
        self,
        placed: placement::Placed,
        mode: BuildMode<'_>,
    ) -> Result<Result<(placement::Placed, Sources, Tags), Problems>, String> {
        let Self {
            root,
            plan,
            sources,
        } = self;
        let (resolved, tags, interrupted) = match mode {
            BuildMode::Docker { engine, hold } => {
                let mut builds = Builds::new(root, DockerBackend { engine, hold });
                let resolved = plan.resolve(jobs(), &mut builds);
                (resolved, builds.tags, builds.interrupted)
            }
            BuildMode::BuildKit {
                buildkit,
                provider_targets,
            } => {
                let targeted = match resolve_targets(&placed, plan, provider_targets)? {
                    Ok(targeted) => targeted,
                    Err(problems) => return Ok(Err(problems)),
                };
                let mut builds = Builds::new(
                    root,
                    BuildKitBackend {
                        buildkit,
                        platform: Platform::sandboxd(),
                        waiting: Vec::new(),
                    },
                );
                let resolved = targeted.resolve(jobs(), &mut builds);
                (resolved, builds.tags, builds.interrupted)
            }
        };
        if let Some(signal) = interrupted {
            return Err(format!(
                "building the task's images was interrupted by {}",
                signal_name(signal)
            ));
        }
        let workflow = match resolved {
            Ok(built) => built,
            Err(problems) => return Ok(Err(problems)),
        };
        let placed = placed.with_built_workflow(workflow)?;
        Ok(Ok((placed, sources, tags)))
    }
}

pub(super) struct PreparedNode {
    pub(super) build: PreparedBuild,
    pub(super) library: Option<Library>,
}

struct WaitingBuild {
    index: usize,
    repository: String,
    stage: String,
    pending: Box<PendingBuild>,
    library: Option<Library>,
}

enum StartOutcome {
    Found(Built),
    Building(Building),
    Queued,
    Failed(String),
    Interrupted,
}

trait BuildBackend {
    type Target;

    fn platform(&self) -> Option<&Platform>;

    fn probe(
        &mut self,
        prepared: &PreparedBuild,
        target: &Self::Target,
    ) -> Result<Option<Built>, String>;

    fn start(
        &mut self,
        index: usize,
        repository: &str,
        stage: &str,
        prepared: PreparedNode,
        contexts: &BTreeMap<&str, &Built>,
        target: &Self::Target,
    ) -> StartOutcome;

    fn has_waiting(&self) -> bool;

    fn poll_waiting(
        &mut self,
        ended: &mut Vec<(usize, Result<Built, String>)>,
        started: &mut Vec<(usize, String, String, Building)>,
    ) -> Option<usize>;

    fn cancel_waiting(&mut self, why: &str, ended: &mut Vec<(usize, Result<Built, String>)>);
}

struct DockerBackend<'a> {
    engine: &'a Engine,
    hold: &'a mut dyn engine::Hold,
}

impl BuildBackend for DockerBackend<'_> {
    type Target = ();

    fn platform(&self) -> Option<&Platform> {
        None
    }

    fn probe(&mut self, prepared: &PreparedBuild, (): &()) -> Result<Option<Built>, String> {
        self.engine.probe(prepared, self.hold)
    }

    fn start(
        &mut self,
        _: usize,
        _: &str,
        _: &str,
        prepared: PreparedNode,
        contexts: &BTreeMap<&str, &Built>,
        (): &(),
    ) -> StartOutcome {
        let contexts: BTreeMap<String, &Built> = contexts
            .iter()
            .map(|(name, built)| ((*name).to_owned(), *built))
            .collect();
        let _library = prepared.library;
        match self
            .engine
            .start_prepared(prepared.build, &contexts, self.hold)
        {
            Ok(Started::Found(built)) => StartOutcome::Found(built),
            Ok(Started::Building(started)) => StartOutcome::Building(started),
            Err(why) => StartOutcome::Failed(why),
        }
    }

    fn has_waiting(&self) -> bool {
        false
    }

    fn poll_waiting(
        &mut self,
        _: &mut Vec<(usize, Result<Built, String>)>,
        _: &mut Vec<(usize, String, String, Building)>,
    ) -> Option<usize> {
        None
    }

    fn cancel_waiting(&mut self, _: &str, _: &mut Vec<(usize, Result<Built, String>)>) {}
}

struct BuildKitBackend<'a> {
    buildkit: &'a engine::BuildKit,
    platform: Platform,
    waiting: Vec<WaitingBuild>,
}

impl BuildBackend for BuildKitBackend<'_> {
    type Target = ResolvedTarget;

    fn platform(&self) -> Option<&Platform> {
        Some(&self.platform)
    }

    fn probe(
        &mut self,
        prepared: &PreparedBuild,
        target: &ResolvedTarget,
    ) -> Result<Option<Built>, String> {
        self.buildkit.probe_registry(prepared, &target.targets)
    }

    fn start(
        &mut self,
        index: usize,
        repository: &str,
        stage: &str,
        prepared: PreparedNode,
        contexts: &BTreeMap<&str, &Built>,
        target: &ResolvedTarget,
    ) -> StartOutcome {
        let owned_contexts: BTreeMap<String, Built> = contexts
            .iter()
            .map(|(name, built)| ((*name).to_owned(), (*built).clone()))
            .collect();
        let library = prepared.library;
        match self.buildkit.try_start_prepared_to_registry(
            prepared.build,
            owned_contexts,
            target.targets.clone(),
            &|| stdx::signal::caught().is_some(),
        ) {
            Ok(TryStarted::Found(built)) => StartOutcome::Found(built),
            Ok(TryStarted::Building(started)) => StartOutcome::Building(started),
            Ok(TryStarted::Contended(pending)) => {
                self.waiting.push(WaitingBuild {
                    index,
                    repository: repository.to_owned(),
                    stage: stage.to_owned(),
                    pending,
                    library,
                });
                StartOutcome::Queued
            }
            Err(WaitError::Interrupted) => StartOutcome::Interrupted,
            Err(WaitError::Failed(why)) => StartOutcome::Failed(why),
        }
    }

    fn has_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    fn poll_waiting(
        &mut self,
        ended: &mut Vec<(usize, Result<Built, String>)>,
        started: &mut Vec<(usize, String, String, Building)>,
    ) -> Option<usize> {
        if self.waiting.is_empty() {
            return None;
        }
        let mut remaining = Vec::new();
        let mut iter = std::mem::take(&mut self.waiting).into_iter();
        while let Some(waiting) = iter.next() {
            let WaitingBuild {
                index,
                repository,
                stage,
                pending,
                library,
            } = waiting;
            match self
                .buildkit
                .try_start_pending(*pending, &|| stdx::signal::caught().is_some())
            {
                Ok(TryStarted::Found(built)) => ended.push((index, Ok(built))),
                Ok(TryStarted::Building(building)) => {
                    drop(library);
                    started.push((index, repository, stage, building));
                }
                Ok(TryStarted::Contended(pending)) => remaining.push(WaitingBuild {
                    index,
                    repository,
                    stage,
                    pending,
                    library,
                }),
                Err(WaitError::Interrupted) => {
                    remaining.extend(iter);
                    self.waiting = remaining;
                    return Some(index);
                }
                Err(WaitError::Failed(why)) => ended.push((index, Err(why))),
            }
        }
        self.waiting = remaining;
        None
    }

    fn cancel_waiting(&mut self, why: &str, ended: &mut Vec<(usize, Result<Built, String>)>) {
        for waiting in self.waiting.drain(..) {
            ended.push((waiting.index, Err(why.to_owned())));
        }
    }
}

const POLL_FIRST_PAUSE: Duration = Duration::from_millis(1);
const POLL_MAX_PAUSE: Duration = Duration::from_millis(10);

struct Builds<'a, M> {
    root: &'a Root,
    building: Vec<((usize, String), Building)>,
    said: BTreeSet<String>,
    backend: M,
    tags: Tags,
    interrupted: Option<Signal>,
}

impl<'a, M: BuildBackend> Builds<'a, M> {
    fn new(root: &'a Root, backend: M) -> Self {
        Self {
            root,
            building: Vec::new(),
            said: BTreeSet::new(),
            backend,
            tags: Tags::new(),
            interrupted: None,
        }
    }

    fn check_interrupted(&mut self) -> Option<String> {
        let signal = self.interrupted.or_else(stdx::signal::caught)?;
        self.interrupted = Some(signal);
        Some(format!("interrupted by {}", signal_name(signal)))
    }

    fn prepare(&mut self, declared: &Declared<'_, PreparedNode>) -> Result<PreparedNode, String> {
        if let Some(why) = self.check_interrupted() {
            return Err(why);
        }
        self.root.prepare(declared, self.backend.platform())
    }

    fn probe(
        &mut self,
        prepared: &PreparedNode,
        target: &M::Target,
    ) -> Result<Option<Built>, String> {
        if let Some(why) = self.check_interrupted() {
            return Err(why);
        }
        let found = self.backend.probe(&prepared.build, target)?;
        if let Some(built) = &found {
            self.tags
                .insert(built.image().clone(), built.tag().to_owned());
        }
        Ok(found)
    }

    fn record_building(&mut self, index: usize, repository: &str, stage: &str, started: Building) {
        if self.said.insert(repository.to_owned()) {
            say(format_args!("building an image in {repository}"));
        }
        self.building
            .push(((index, format!("{repository}{stage}")), started));
    }

    fn cancel_all(&mut self, why: &str, ended: &mut Vec<(usize, Result<Built, String>)>) {
        for (index, _) in engine::cancel_all(&mut self.building) {
            ended.push((index, Err(why.to_owned())));
        }
        self.backend.cancel_waiting(why, ended);
    }

    fn start_ready(
        &mut self,
        ready: Vec<ReadyBuild<'_, PreparedNode, Built, M::Target>>,
        ended: &mut Vec<(usize, Result<Built, String>)>,
    ) {
        let mut iter = ready.into_iter();
        while let Some(ReadyBuild {
            index,
            prepared,
            declared,
            target,
        }) = iter.next()
        {
            if let Some(why) = self.check_interrupted() {
                self.cancel_remaining(index, iter.map(|item| item.index), &why, ended);
                return;
            }
            let (repository, stage) = image(&declared);
            match self.backend.start(
                index,
                repository,
                &stage,
                prepared,
                &declared.contexts,
                target,
            ) {
                StartOutcome::Found(built) => ended.push((index, Ok(built))),
                StartOutcome::Building(started) => {
                    self.record_building(index, repository, &stage, started);
                }
                StartOutcome::Queued => {}
                StartOutcome::Failed(why) => ended.push((index, Err(why))),
                StartOutcome::Interrupted => {
                    let why = self
                        .check_interrupted()
                        .unwrap_or_else(|| "interrupted".to_owned());
                    self.cancel_remaining(index, iter.map(|item| item.index), &why, ended);
                    return;
                }
            }
        }
    }

    fn cancel_remaining(
        &mut self,
        current: usize,
        rest: impl Iterator<Item = usize>,
        why: &str,
        ended: &mut Vec<(usize, Result<Built, String>)>,
    ) {
        ended.push((current, Err(why.to_owned())));
        for index in rest {
            ended.push((index, Err(why.to_owned())));
        }
        self.cancel_all(why, ended);
    }

    fn step(
        &mut self,
        ready: Vec<ReadyBuild<'_, PreparedNode, Built, M::Target>>,
    ) -> Vec<(usize, Result<Built, String>)> {
        let mut ended = Vec::new();
        self.start_ready(ready, &mut ended);
        let mut pause = POLL_FIRST_PAUSE;
        while ended.is_empty() && (!self.building.is_empty() || self.backend.has_waiting()) {
            if let Some(why) = self.check_interrupted() {
                self.cancel_all(&why, &mut ended);
                break;
            }
            let mut newly_started = Vec::new();
            let interrupted_index = self.backend.poll_waiting(&mut ended, &mut newly_started);
            for (index, repository, stage, building) in newly_started {
                self.record_building(index, &repository, &stage, building);
            }
            if let Some(index) = interrupted_index {
                let why = self
                    .check_interrupted()
                    .unwrap_or_else(|| "interrupted".to_owned());
                ended.push((index, Err(why.clone())));
                self.cancel_all(&why, &mut ended);
                break;
            }
            if !ended.is_empty() {
                break;
            }
            if !self.building.is_empty()
                && let Some(((index, image), built)) = engine::try_finish(&mut self.building)
            {
                match &built {
                    Ok(_) => say(format_args!("built an image in {image}")),
                    Err(_) => say(format_args!("the build of an image in {image} failed")),
                }
                ended.push((index, built));
                break;
            }
            thread::sleep(pause);
            pause = (pause * 2).min(POLL_MAX_PAUSE);
        }
        for (_, result) in &ended {
            if let Ok(built) = result {
                self.tags
                    .insert(built.image().clone(), built.tag().to_owned());
            }
        }
        ended
    }
}

impl<M: BuildBackend> Resolver<M::Target> for Builds<'_, M> {
    type Prepared = PreparedNode;
    type Built = Built;

    fn prepare(
        &mut self,
        _: usize,
        declared: Declared<'_, PreparedNode>,
        _: &M::Target,
    ) -> Result<PreparedNode, String> {
        Builds::prepare(self, &declared)
    }

    fn probe(
        &mut self,
        _: usize,
        prepared: &PreparedNode,
        target: &M::Target,
    ) -> Result<Option<Built>, String> {
        Builds::probe(self, prepared, target)
    }

    fn step(
        &mut self,
        ready: Vec<ReadyBuild<'_, PreparedNode, Built, M::Target>>,
    ) -> Vec<(usize, Result<Built, String>)> {
        Builds::step(self, ready)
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

// This machine's, though the builds run on the engine, which may be another's: they are its
// processes that wait on the engine, and hash and stage what it builds.
fn jobs() -> NonZeroUsize {
    thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}
