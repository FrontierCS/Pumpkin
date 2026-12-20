//! Evaluate a workflow to a [`Plan`] without building its images.
//!
//! The caller supplies source through a [`Loader`] and limits the evaluation
//! with [`Bounds`]. A body can interact with the running workflow only through
//! the [`Host`] passed to [`call`].

#![no_std]

extern crate alloc;

mod builtins;
mod eval;
mod ir;
mod json;
mod plan;
mod problem;
mod pumpkin;
mod syntax;
mod value;

#[cfg(test)]
mod reference;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

pub use eval::body::{Body, BodyKind, Host};
pub use ir::SourceMap;
pub use plan::{Declared, ImageUse, Plan, ReadyBuild, Recipe, Resolver, TargetedPlan};
pub use problem::{Finding, Problems};
pub use schema::ir::{Label, Root};

use crate::eval::Purpose;
use crate::plan::Planned;

/// How deep a file's syntax, an evaluation, and the values it makes may nest: brackets, calls,
/// indexes, unary operators, conditional expressions, comprehensions' clauses and blocks, in a
/// file and through the calls an evaluation is in; and lists, tuples, dicts and functions'
/// defaults in a value.
// One more than the 127 levels that `serde_json` reads, as no IR nested deeper reaches a run; it
// also bounds the stack of every walk over a file's syntax or a value, a value's drop included.
const MAX_NESTING: usize = 128;

/// The stack that a thread calling [`evaluate`], [`check`] or [`call`] needs: on a smaller one, a
/// file that nests deep enough overflows it, which aborts the process.
// 2.4 times the most an evaluation was measured to take, about 3.3 MiB in a debug build and
// 1.2 MiB in an optimized one, so that frames may grow with the code or the toolchain. The tests'
// `bad/stack` nests in the shape measured deepest, so that growth past the margin aborts them.
pub const STACK_BYTES: usize = 8 << 20;

/// How much an evaluation may compute and make: it takes at most `steps` steps, each an
/// expression evaluated or a value visited, and its values take at most `bytes`, as `value`'s
/// budget counts them.
#[derive(Clone, Copy)]
pub struct Bounds {
    pub steps: u64,
    pub bytes: usize,
}

impl Bounds {
    // Limit both work and allocation. A short expression can exhaust either
    // budget through nested comprehensions or repeated doubling.
    pub const WORKFLOW: Self = Self {
        steps: 1_000_000,
        bytes: 256 << 20,
    };
}

/// Evaluate the entry and each file it loads once. The calling thread needs
/// [`STACK_BYTES`] of stack.
///
/// Report syntax, name resolution and evaluation errors before checking for
/// a missing `workflow()` call and undeclared arguments.
pub fn evaluate(
    entry: &Label,
    loader: &mut impl Loader,
    args: &Args,
    bounds: Bounds,
) -> Result<Plan, Problems> {
    let budget = value::Budget::new(bounds);
    let planned = Planned::new(args);
    let package = entry.path().rsplit_once('/').map_or("", |(dir, _)| dir);
    let purpose = Purpose::Workflow {
        package: String::from(package),
    };
    let mut evaluation = eval::Evaluation::new(loader, purpose, planned, &budget);
    if let Err(problems) = evaluation.entry(entry) {
        return Err(evaluation.sources.problems(problems));
    }
    evaluation
        .planned
        .finish(entry, evaluation.sources, budget.steps.clone())
}

/// Checks, without calling it, that `body` takes a call of `kind`, on an evaluation of its file,
/// each file read through `loader` once, given `args`, within `bounds`, on a [`STACK_BYTES`] stack.
///
/// # Errors
///
/// An evaluation's problem; no function `body.def` in the file; or, in source order, each parameter
/// that doesn't fit: a default or incorrect annotation on the handle, payload or outputs;
/// an extra positional parameter in a final body, or one not annotated `str`, `int` or `bool`; one
/// without a default that `body.keywords` misses; each keyword that names none, or doesn't fit.
pub fn check(
    body: &Body<'_>,
    kind: BodyKind,
    loader: &mut impl Loader,
    args: &Args,
    bounds: Bounds,
) -> Result<(), Problems> {
    let budget = value::Budget::new(bounds);
    let planned = Planned::new(args);
    let purpose = Purpose::Check;
    let mut evaluation = eval::Evaluation::new(loader, purpose, planned, &budget);
    match evaluation.body(body, kind) {
        Ok(_) => Ok(()),
        Err(problems) => Err(evaluation.sources.problems(problems)),
    }
}

/// Calls the body that `body` names, on an evaluation of its file as [`check`] has it.
///
/// The body's second argument is the payload, or the per-role outputs for a final call.
///
/// # Errors
///
/// Fails if [`check`] refuses the body, the arguments do not match its parameters, or the body
/// fails. The returned dict must fit the sandbox protocol's size and nesting limits.
pub fn call(
    body: &Body<'_>,
    host: Host<'_>,
    arguments: &BTreeMap<schema::ir::Name, schema::ir::ArgumentValue>,
    loader: &mut impl Loader,
    args: &Args,
    bounds: Bounds,
) -> Result<Vec<(schema::ir::Name, serde_json::Value)>, Problems> {
    let budget = value::Budget::new(bounds);
    let planned = Planned::new(args);
    let kind = match &host {
        Host::Job(_) => BodyKind::Job,
        Host::Final(..) => BodyKind::Final,
    };
    let purpose = Purpose::Call(host);
    let mut evaluation = eval::Evaluation::new(loader, purpose, planned, &budget);
    let returned = match evaluation.body(body, kind) {
        Ok(read) => (evaluation.returned(&read, arguments)).map_err(Vec::from),
        Err(problems) => Err(problems),
    };
    returned.map_err(|problems| evaluation.sources.problems(problems))
}

/// Where an evaluation reads its source, below either [`Root`].
pub trait Loader {
    /// The text of the file at `label`, or why it can't be read, which the evaluation reports at
    /// the `load` that names it, or as the first file's problem.
    fn load(&mut self, label: &Label) -> Result<String, String>;
}

/// The `--arg`s given to an evaluation, each the text of a value that an `arg()` call reads, by
/// its name.
#[derive(Debug)]
pub struct Args(BTreeMap<String, String>);

impl Args {
    /// The `--arg`s that `given` writes, as [`schema::ir::argument::texts`] reads them.
    ///
    /// # Errors
    ///
    /// What [`schema::ir::argument::texts`] refuses.
    pub fn parse<'g>(given: impl IntoIterator<Item = &'g str>) -> Result<Self, Vec<String>> {
        schema::ir::argument::texts(given).map(Self)
    }

    /// Each arg's name and value, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        (self.0.iter()).map(|(name, value)| (name.as_str(), value.as_str()))
    }
}
