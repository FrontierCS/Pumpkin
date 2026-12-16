//! What an evaluation gives: a [`Plan`] of the images it declares and of the workflow that names
//! them, which the IR's types and rules check once the images have IDs.
//!
//! The images are declared in the order the calls of `image()` run, so that each comes after the
//! images it is built on, and an image declared again, equal to one before, is that one. An
//! image's problems, from its check or its build, are at the call that declares it, with the calls
//! it is in.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZeroUsize;

use schema::ir;
use schema::sandbox::RelativePath;
use schema::workflow::{RoleId, Workflow};

use crate::problem::{Fault, Finding, Problem, Problems, Sources, list};
use crate::value::{ImageId, Key, Kind, Span, Value};
use crate::{Args, Label, SourceMap};

/// Where a declared image is directly referenced in the workflow's IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUse {
    /// Used as a role's image or a companion's image of that role.
    Role(RoleId),
    /// Referenced in another workflow field (such as an environment variable or command).
    Other,
}

// What `pumpkin`'s functions have recorded of an evaluation so far.
pub(crate) struct Planned<'a> {
    pub(crate) args: &'a Args,
    pub(crate) workflow: Option<WorkflowCall>,
    /// Each arg an `arg()` call has declared, with its first call.
    pub(crate) declared: BTreeMap<String, Span>,
    pub(crate) images: Vec<Declaration>,
}

impl<'a> Planned<'a> {
    pub(crate) fn new(args: &'a Args) -> Self {
        Self {
            args,
            workflow: None,
            declared: BTreeMap::new(),
            images: Vec::new(),
        }
    }

    // The name of each `--arg` given that no `arg()` call has declared so far, sorted.
    pub(crate) fn given_undeclared(&self) -> impl Iterator<Item = &str> {
        (self.args.0.keys())
            .map(String::as_str)
            .filter(|name| !self.declared.contains_key(*name))
    }

    fn undeclared(&self, entry: &Label) -> Vec<Problem> {
        let declared: Vec<&str> = self.declared.keys().map(String::as_str).collect();
        let expected = if declared.is_empty() {
            String::from(", as none is made: drop it")
        } else {
            format!(": give one of {}", list(&declared))
        };
        self.given_undeclared()
            .map(|name| {
                let name = name.escape_debug();
                let message = format!("`--arg {name}` is declared by no `arg()` call{expected}");
                Problem::file(entry, message)
            })
            .collect()
    }
}

// What a `workflow()` call gives: a dict of its keyword arguments, the IR's fields.
pub(crate) struct WorkflowCall {
    pub(crate) at: Span,
    /// Made at the call, with each key at its keyword.
    pub(crate) fields: Value,
}

// An image, and where it was first declared, for the problems that building it finds.
pub(crate) struct Declaration {
    pub(crate) image: Image,
    place: Place,
}

// Two images that are equal are one: declaring the same one again gives the first.
#[derive(PartialEq)]
pub(crate) struct Image {
    pub(crate) recipe: Recipe,
    pub(crate) contexts: BTreeMap<String, ImageId>,
}

// A call that declares an image, and the calls of functions that it is in, innermost first.
pub(crate) struct Place {
    pub(crate) at: Span,
    pub(crate) calls: Vec<(String, Span)>,
}

impl Place {
    fn fault(&self, message: String) -> Fault {
        let fault = Fault::new(self.at, message);
        (self.calls.iter()).fold(fault, |fault, (note, at)| {
            fault.note(note.clone(), Some(*at))
        })
    }
}

pub(crate) fn declare(images: &mut Vec<Declaration>, image: Image, place: Place) -> ImageId {
    if let Some(found) = images.iter().position(|declared| declared.image == image) {
        return ImageId(found);
    }
    images.push(Declaration { image, place });
    ImageId(images.len() - 1)
}

/// What builds an image, which `image()` declares.
#[derive(Debug, PartialEq, Eq)]
pub struct Recipe {
    /// The directory the image is built from, with `mounts`.
    pub context: Label,
    /// The recipe's path in the context.
    pub recipe: RelativePath,
    /// Each directory mounted in the context, by its path there.
    pub mounts: BTreeMap<RelativePath, Label>,
    /// The stage it builds; the recipe's last without one.
    pub target: Option<recipe::Stage>,
    /// Each build argument's value, by its name.
    pub args: BTreeMap<String, String>,
    /// The repository that the image is tagged in, a name Docker takes for one: `pumpkin/`, the
    /// context's path below the task's root and the recipe's directory in the context, or
    /// `pumpkin-library/` and the same, for a context of the standard library.
    pub repository: String,
}

/// An image to build, as [`Resolver::step`] asks for it, `B` being what a build gives: its recipe,
/// and each image of its named contexts, built before, by its name.
#[derive(Debug)]
pub struct Declared<'p, B> {
    pub recipe: &'p Recipe,
    pub contexts: BTreeMap<&'p str, &'p B>,
}

/// A missed image whose dependencies are resolved and that is ready to build in [`Resolver::step`].
pub struct ReadyBuild<'a, P, B, T> {
    pub index: usize,
    pub prepared: P,
    pub declared: Declared<'a, B>,
    pub target: &'a T,
}

/// Drives [`TargetedPlan::resolve`] and [`Plan::resolve`]: prepares reachable inputs once
/// bottom-up, probes caches top-down from workflow roots (skipping ancestors of cache hits), and
/// builds only missed images.
pub trait Resolver<T = ()> {
    /// Prepared inputs for one image, computed once bottom-up before probing.
    type Prepared;
    /// A resolved (cached or built) image.
    type Built: AsRef<ir::Image>;

    /// Computes inputs for image `index` given its already-prepared parent contexts and target.
    fn prepare(
        &mut self,
        index: usize,
        declared: Declared<'_, Self::Prepared>,
        target: &T,
    ) -> Result<Self::Prepared, String>;

    /// Probes the cache for image `index`. Returning `Ok(Some(_))` skips probing and building its
    /// parents unless another missed image depends on them.
    fn probe(
        &mut self,
        index: usize,
        prepared: &Self::Prepared,
        target: &T,
    ) -> Result<Option<Self::Built>, String>;

    /// Starts ready images and returns the completed ones. An empty batch yields
    /// to the caller of [`Resolution::step`] until more work can finish.
    fn step(
        &mut self,
        ready: Vec<ReadyBuild<'_, Self::Prepared, Self::Built, T>>,
    ) -> Vec<(usize, Result<Self::Built, String>)>;
}

/// What an evaluation declares: its images, and its workflow.
pub struct Plan {
    sources: Sources,
    workflow: WorkflowCall,
    images: Vec<Declaration>,
    stand_ins: Vec<Option<ir::Image>>,
}

impl Plan {
    /// The plan of the evaluation of the entry at `entry`, which has run, reading `sources`;
    /// refused if the entry calls no `workflow()`, or an `--arg` given names no arg that an
    /// `arg()` call declares, each one.
    pub(crate) fn new(
        entry: &Label,
        sources: Sources,
        planned: Planned<'_>,
    ) -> Result<Self, Problems> {
        let undeclared = planned.undeclared(entry);
        let problems = match planned.workflow {
            Some(workflow) if undeclared.is_empty() => {
                return Ok(Self {
                    stand_ins: stand_ins(&workflow.fields, planned.images.len()),
                    sources,
                    workflow,
                    images: planned.images,
                });
            }
            Some(_) => undeclared,
            None => {
                let message = "this file calls no `workflow()`: call it once, with the workflow";
                let mut problems = Vec::from([Problem::file(entry, message)]);
                problems.extend(undeclared);
                problems
            }
        };
        Err(Problems::new(sources, problems))
    }

    /// Calls `lint` with the label and text of each file the evaluation read, and gives its
    /// findings as problems.
    ///
    /// # Panics
    ///
    /// A finding's span isn't within its file's text, on characters' boundaries.
    pub fn lint<E>(
        &self,
        mut lint: impl FnMut(&Label, &str) -> Result<Vec<Finding>, E>,
    ) -> Result<Result<(), Problems>, E> {
        let mut problems = Vec::new();
        for (file, label, text) in self.sources.files() {
            for Finding { span, message } in lint(label, text)? {
                assert!(
                    text.get(span.clone()).is_some(),
                    "a finding in `{label}` is about {span:?}, which isn't within its text"
                );
                let at = Span {
                    file,
                    start: span.start,
                    end: span.end,
                };
                problems.push(Problem::At(Fault::new(at, message)));
            }
        }
        if problems.is_empty() {
            Ok(Ok(()))
        } else {
            Ok(Err(Problems::new(self.sources.clone(), problems)))
        }
    }

    /// Checks each image's recipe with `recipes`, which gives the problems it finds (such as a
    /// recipe that is no file), sorted, given the recipe and the names of its contexts; and gives
    /// the workflow, its images standing as IDs of their own, which no build gave, with where its
    /// source wrote each of its values. A build leaves each value where it was written.
    ///
    /// # Errors
    ///
    /// Each problem `recipes` gives, at the call declaring the recipe's image; and the first
    /// value the IR's types refuse, or every IR rule the workflow breaks, [`Workflow::parse`]'s.
    pub fn check(
        &self,
        mut recipes: impl FnMut(&Recipe, &[&str]) -> Vec<String>,
    ) -> Result<(Workflow, SourceMap), Problems> {
        let mut problems = Vec::new();
        for Declaration { image, place } in &self.images {
            let Image { recipe, contexts } = image;
            let names: Vec<&str> = contexts.keys().map(String::as_str).collect();
            let found = recipes(recipe, &names).into_iter();
            problems.extend(found.map(|message| Problem::At(place.fault(message))));
        }
        match self.workflow_with_refs(&self.stand_ins) {
            Ok((workflow, map, _)) if problems.is_empty() => Ok((workflow, map)),
            Ok(_) => Err(Problems::new(self.sources.clone(), problems)),
            Err(found) => {
                problems.extend(found);
                Err(Problems::new(self.sources.clone(), problems))
            }
        }
    }

    /// Assigns a build target `T` to every reachable image in reverse topological order
    /// (dependents before their named-context dependencies), skipping unreachable images.
    ///
    /// # Errors
    ///
    /// Outer [`Problems`] if the workflow fails IR checking, or inner `E` on the first `assign`
    /// failure.
    pub fn with_targets<T, E>(
        self,
        mut assign: impl FnMut(&[ImageUse], &[&T]) -> Result<T, E>,
    ) -> Result<Result<TargetedPlan<T>, E>, Problems> {
        let count = self.images.len();
        let (workflow, _, refs) = self
            .workflow_with_refs(&self.stand_ins)
            .map_err(|problems| Problems::new(self.sources.clone(), problems))?;
        let mut uses: Vec<Vec<ImageUse>> = alloc::vec![Vec::new(); count];
        for (pointer, id) in refs {
            let entry = classify_image_use(&workflow, &pointer);
            if !uses[id.0].contains(&entry) {
                uses[id.0].push(entry);
            }
        }
        let mut dependents: Vec<Vec<usize>> = alloc::vec![Vec::new(); count];
        for (index, decl) in self.images.iter().enumerate() {
            for &dep in decl.image.contexts.values() {
                if !dependents[dep.0].contains(&index) {
                    dependents[dep.0].push(index);
                }
            }
        }
        let mut targets: Vec<Option<T>> = (0..count).map(|_| None).collect();
        // Declarations are topologically ordered, so every dependent has a larger index.
        for index in (0..count).rev() {
            let downstream: Vec<&T> = dependents[index]
                .iter()
                .filter_map(|&dep| targets[dep].as_ref())
                .collect();
            if uses[index].is_empty() && downstream.is_empty() {
                continue;
            }
            match assign(&uses[index], &downstream) {
                Ok(target) => targets[index] = Some(target),
                Err(error) => return Ok(Err(error)),
            }
        }
        let roots = uses.iter().map(|u| !u.is_empty()).collect();
        Ok(Ok(TargetedPlan {
            plan: self,
            targets,
            roots,
        }))
    }

    /// Resolves the workflow's images top-down through `resolver`, skipping ancestors of cache
    /// hits, then builds only the missed subgraph with at most `jobs` concurrent builds.
    ///
    /// # Errors
    ///
    /// Preparation, probe, or build failures at each image's declaration, or workflow problems.
    pub fn resolve<R: Resolver<()>>(
        self,
        jobs: NonZeroUsize,
        resolver: &mut R,
    ) -> Result<Workflow, Problems> {
        self.local()?.resolve(jobs, resolver)
    }

    /// Assigns all reachable images to the same local builder.
    pub fn local(self) -> Result<TargetedPlan<()>, Problems> {
        match self.with_targets(|_, _| Ok::<(), core::convert::Infallible>(()))? {
            Ok(targeted) => Ok(targeted),
            Err(never) => match never {},
        }
    }

    fn workflow_with_refs(
        &self,
        images: &[Option<ir::Image>],
    ) -> Result<(Workflow, SourceMap, crate::ir::ImageRefs), Vec<Problem>> {
        let fields = &self.workflow.fields;
        let (ir, map, refs) = crate::ir::workflow(fields, images, &self.sources)?;
        match Workflow::parse(&ir) {
            Ok(workflow) => Ok((workflow, map, refs)),
            Err(errors) => {
                let faults = crate::ir::locate(&map, errors.as_slice());
                Err(faults.into_iter().map(Problem::At).collect())
            }
        }
    }
}

/// A [`Plan`] with a resolved target `T` paired with each reachable image.
pub struct TargetedPlan<T> {
    plan: Plan,
    targets: Vec<Option<T>>,
    roots: Vec<bool>,
}

impl<T> TargetedPlan<T> {
    /// Iterates over the targets assigned to reachable images in declaration order.
    pub fn targets(&self) -> impl Iterator<Item = &T> {
        self.targets.iter().flatten()
    }

    /// Resolves the workflow's images top-down through `resolver`, skipping ancestors of cache
    /// hits, then builds only the missed subgraph with at most `jobs` concurrent builds.
    ///
    /// # Panics
    ///
    /// `resolver.step` gives no build while some run, or one that it wasn't given or gave already.
    pub fn resolve<R: Resolver<T>>(
        self,
        jobs: NonZeroUsize,
        resolver: &mut R,
    ) -> Result<Workflow, Problems> {
        let Some(workflow) = self.schedule(jobs, resolver)?.step(resolver) else {
            unreachable!("a synchronous resolver must return a completion while builds run")
        };
        workflow
    }

    /// Prepares inputs and probes caches once. Advance the missed builds with
    /// [`Resolution::step`] whenever the resolver can make progress.
    pub fn schedule<R: Resolver<T>>(
        self,
        jobs: NonZeroUsize,
        resolver: &mut R,
    ) -> Result<Resolution<T, R::Prepared, R::Built>, Problems> {
        let prepared = self.prepare_reachable(resolver)?;
        let probed = self.probe_top_down(prepared, resolver)?;
        Ok(Resolution {
            plan: self,
            jobs,
            probed,
            running: BTreeSet::new(),
            failed: Vec::new(),
        })
    }

    fn prepare_reachable<R: Resolver<T>>(
        &self,
        resolver: &mut R,
    ) -> Result<Vec<Option<R::Prepared>>, Problems> {
        let mut prepared: Vec<Option<R::Prepared>> =
            (0..self.plan.images.len()).map(|_| None).collect();
        let mut failed: Vec<(usize, String)> = Vec::new();
        for (index, (Declaration { image, .. }, target)) in
            self.plan.images.iter().zip(&self.targets).enumerate()
        {
            let Some(target) = target else {
                continue;
            };
            if !image
                .contexts
                .values()
                .all(|base| prepared[base.0].is_some())
            {
                continue;
            }
            match resolver.prepare(index, declared(image, &prepared), target) {
                Ok(value) => prepared[index] = Some(value),
                Err(why) => failed.push((index, why)),
            }
        }
        if failed.is_empty() {
            Ok(prepared)
        } else {
            Err(self.build_problems(failed))
        }
    }

    fn probe_top_down<R: Resolver<T>>(
        &self,
        mut prepared: Vec<Option<R::Prepared>>,
        resolver: &mut R,
    ) -> Result<Probed<R::Prepared, R::Built>, Problems> {
        let count = self.plan.images.len();
        let mut done: Vec<Option<R::Built>> = (0..count).map(|_| None).collect();
        let mut need_build: Vec<Option<R::Prepared>> = (0..count).map(|_| None).collect();
        let mut failed: Vec<(usize, String)> = Vec::new();
        let mut queue: VecDeque<usize> = (0..count).filter(|&i| self.roots[i]).collect();
        while let Some(index) = queue.pop_front() {
            let (Some(target), Some(prep)) = (self.targets[index].as_ref(), prepared[index].take())
            else {
                continue;
            };
            match resolver.probe(index, &prep, target) {
                Ok(Some(built)) => done[index] = Some(built),
                Ok(None) => {
                    need_build[index] = Some(prep);
                    for &dep in self.plan.images[index].image.contexts.values() {
                        if prepared[dep.0].is_some() {
                            queue.push_back(dep.0);
                        }
                    }
                }
                Err(why) => failed.push((index, why)),
            }
        }
        if failed.is_empty() {
            Ok(Probed { done, need_build })
        } else {
            Err(self.build_problems(failed))
        }
    }

    fn build_problems(&self, mut failed: Vec<(usize, String)>) -> Problems {
        // By the order of the declarations, whatever the order the builds ended in.
        failed.sort_by_key(|(index, _)| *index);
        let problems = (failed.into_iter())
            .map(|(index, why)| {
                let fault = (self.plan.images[index].place)
                    .fault(format!("building the image failed: {why}"));
                Problem::At(fault)
            })
            .collect();
        Problems::new(self.plan.sources.clone(), problems)
    }
}

struct Probed<P, B> {
    done: Vec<Option<B>>,
    need_build: Vec<Option<P>>,
}

/// The builds still needed by a workflow. Waiting for a digest lock occupies a
/// driver slot, just like a running build.
pub struct Resolution<T, P, B> {
    plan: TargetedPlan<T>,
    jobs: NonZeroUsize,
    probed: Probed<P, B>,
    running: BTreeSet<usize>,
    failed: Vec<(usize, String)>,
}

impl<T, P, B: AsRef<ir::Image>> Resolution<T, P, B> {
    /// Returns `None` when the resolver must wait. After the first failure,
    /// drain the outstanding builds without admitting new ones.
    ///
    /// # Panics
    ///
    /// The resolver reports an image it wasn't given or reports it twice.
    pub fn step(
        &mut self,
        resolver: &mut impl Resolver<T, Prepared = P, Built = B>,
    ) -> Option<Result<Workflow, Problems>> {
        let Probed { done, need_build } = &mut self.probed;
        loop {
            let mut ready = Vec::new();
            for (index, (Declaration { image, .. }, pending)) in self
                .plan
                .plan
                .images
                .iter()
                .zip(need_build.iter_mut())
                .enumerate()
            {
                if !self.failed.is_empty() || self.running.len() == self.jobs.get() {
                    break;
                }
                if image.contexts.values().all(|base| done[base.0].is_some())
                    && let Some(prepared) = pending.take()
                    && let Some(target) = &self.plan.targets[index]
                {
                    self.running.insert(index);
                    ready.push(ReadyBuild {
                        index,
                        prepared,
                        declared: declared(image, done),
                        target,
                    });
                }
            }
            if self.running.is_empty() {
                break;
            }
            let ended = resolver.step(ready);
            if ended.is_empty() {
                return None;
            }
            for (index, result) in ended {
                assert!(
                    self.running.remove(&index),
                    "a build step gave image {index}, which it wasn't given, or gave it again"
                );
                match result {
                    Ok(image) => done[index] = Some(image),
                    Err(why) => self.failed.push((index, why)),
                }
            }
        }
        if !self.failed.is_empty() {
            return Some(Err(self
                .plan
                .build_problems(core::mem::take(&mut self.failed))));
        }
        let images: Vec<_> = done
            .iter()
            .map(|built| built.as_ref().map(|b| b.as_ref().clone()))
            .collect();
        let plan = &self.plan.plan;
        Some(
            plan.workflow_with_refs(&images)
                .map(|(workflow, _, _)| workflow)
                .map_err(|problems| Problems::new(plan.sources.clone(), problems)),
        )
    }
}

fn classify_image_use(workflow: &Workflow, pointer: &ir::JsonPointer) -> ImageUse {
    let tokens: Vec<String> = pointer.tokens().collect();
    let slices: Vec<&str> = tokens.iter().map(String::as_str).collect();
    let role_index = match slices.as_slice() {
        ["roles", idx, "image"] | ["roles", idx, "runtime", "runner", "companions", _, "image"] => {
            idx.parse::<usize>().ok()
        }
        _ => None,
    };
    if let Some((role_id, _)) = role_index.and_then(|idx| workflow.roles().nth(idx)) {
        ImageUse::Role(role_id)
    } else {
        ImageUse::Other
    }
}

fn declared<'p, B>(image: &'p Image, done: &'p [Option<B>]) -> Declared<'p, B> {
    let built = |base: &ImageId| match &done[base.0] {
        Some(built) => built,
        None => unreachable!("an image's build starts only once those it is built on are built"),
    };
    let Image { recipe, contexts } = image;
    Declared {
        recipe,
        contexts: (contexts.iter())
            .map(|(name, base)| (name.as_str(), built(base)))
            .collect(),
    }
}

// The IR checks uniqueness while it decodes fields such as model lists and
// asset paths. Assign every declaration a distinct digest before decoding.
fn stand_ins(fields: &Value, count: usize) -> Vec<Option<ir::Image>> {
    if count == 0 {
        return Vec::new();
    }
    let mut reserved = Reserved::default();
    reserved.visit(fields);
    (1_u64..)
        .filter(|n| !reserved.numbers.contains(n))
        .take(count)
        .map(|n| Some(stand_in(n)))
        .collect()
}

#[derive(Default)]
struct Reserved {
    // Immutable backing allocations stay alive throughout the walk. Use addresses
    // only for membership, since a shared value can have exponentially many paths.
    seen: BTreeSet<*const ()>,
    numbers: BTreeSet<u64>,
}

impl Reserved {
    fn first<T>(&mut self, items: &[T]) -> bool {
        !items.is_empty() && self.seen.insert(items.as_ptr().cast())
    }

    fn visit(&mut self, value: &Value) {
        match &value.kind {
            Kind::Str(text) => self.text(text),
            Kind::List(items) | Kind::Tuple(items) if self.first(items) => {
                for item in items.iter() {
                    self.visit(item);
                }
            }
            Kind::Dict(entries) if self.first(entries) => {
                for entry in entries.iter() {
                    if let Key::Str(text) = &entry.key {
                        self.text(text);
                    }
                    self.visit(&entry.value);
                }
            }
            Kind::Function(function) if self.first(&function.defaults) => {
                for default in function.defaults.iter().flatten() {
                    self.visit(default);
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        // A file named by an image cannot also be an asset file's parent.
        if let Some(rest) = text.strip_prefix("sha256:")
            && matches!(rest.as_bytes().get(64), None | Some(b'/'))
            && let Some(hex) = rest.get(..64)
            && let Ok(number) = u64::from_str_radix(hex, 16)
        {
            self.numbers.insert(number);
        }
    }
}

fn stand_in(number: u64) -> ir::Image {
    match ir::Image::try_from(format!("sha256:{number:064x}")) {
        Ok(image) => image,
        Err(error) => unreachable!(
            "`sha256:` and 64 lowercase hexadecimal digits are an image's manifest digest, yet \
             {error}"
        ),
    }
}
