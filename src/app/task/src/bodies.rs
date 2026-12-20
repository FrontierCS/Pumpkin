//! The workflow's bodies, as a check reads them and a run calls them.
//!
//! Each evaluation of a body's file reads the text that the workflow's evaluation read, with the
//! same args, so that it gives the same function, whatever changed on disk since.

use std::collections::BTreeMap;

use lang::{Args, Body, BodyKind, Bounds, Host, Label, Loader, Problems};
use schema::ir::{self, Name};
use schema::workflow::Workflow;
use schema::workflow::body::Target;
use serde_json::{Map, Value};

/// The text of each file that the workflow's evaluation read, by its label.
#[derive(Default)]
pub struct Sources(BTreeMap<Label, String>);

impl Loader for &Sources {
    fn load(&mut self, label: &Label) -> Result<String, String> {
        // A body is a `def` of a file that the workflow's evaluation ran, and that file's loads
        // ran with it, so an evaluation of the body's file reads only what this holds.
        let text = self
            .0
            .get(label)
            .ok_or_else(|| format!("`{label}` is no file that the workflow's evaluation read"))?;
        Ok(text.clone())
    }
}

/// A [`Loader`] that keeps the text of each file that `loader` gives.
pub(crate) struct Keeping<'l, L> {
    loader: &'l mut L,
    kept: Sources,
}

impl<'l, L: Loader> Keeping<'l, L> {
    pub(crate) fn new(loader: &'l mut L) -> Self {
        Self {
            loader,
            kept: Sources::default(),
        }
    }

    pub(crate) fn kept(self) -> Sources {
        self.kept
    }
}

impl Sources {
    /// The text of each file, by its label.
    pub fn texts(&self) -> &BTreeMap<Label, String> {
        &self.0
    }
}

impl<L: Loader> Loader for Keeping<'_, L> {
    fn load(&mut self, label: &Label) -> Result<String, String> {
        let text = self.loader.load(label)?;
        self.kept.0.insert(label.clone(), text.clone());
        Ok(text)
    }
}

/// Checks, without calling it, that each body of `workflow`'s functions, and its final call's,
/// takes a call of its kind, on an evaluation of its file from `sources` with `args`, and gives
/// `sources` back.
///
/// # Errors
///
/// The problems of each body that [`lang::check`] refuses.
pub(crate) fn check(
    workflow: &Workflow,
    sources: Sources,
    args: &Args,
) -> Result<Sources, Problems> {
    let mut seen = Vec::new();
    let jobs = (workflow.job_functions())
        .filter(|(_, function)| {
            let shared = (&function.body, &function.keywords);
            let new = !seen.contains(&shared);
            seen.push(shared);
            new
        })
        .map(|(_, function)| {
            let body = body(&function.body.file, &function.body.def, &function.keywords);
            (body, BodyKind::Job)
        });
    let final_call = workflow.final_call();
    let last = body(
        &final_call.body.file,
        &final_call.body.def,
        &final_call.keywords,
    );
    let mut refused = jobs
        .chain([(last, BodyKind::Final)])
        .filter_map(|(body, kind)| {
            lang::check(&body, kind, &mut &sources, args, Bounds::WORKFLOW).err()
        });
    match refused.next() {
        Some(mut problems) => {
            problems.extend(refused);
            Err(problems)
        }
        None => Ok(sources),
    }
}

fn body<'b>(file: &'b Label, def: &'b Name, keywords: &'b Map<String, Value>) -> Body<'b> {
    Body {
        file,
        def: def.as_str(),
        keywords,
    }
}

/// The bodies of the workflow that a run runs, each called on an evaluation of its file afresh,
/// as `check` has checked it.
pub struct Bodies<'a> {
    sources: &'a Sources,
    args: &'a Args,
}

impl<'a> Bodies<'a> {
    /// The bodies of the workflow evaluated with `args`, whose files `sources` holds, as `check`
    /// gives them.
    pub fn new(sources: &'a Sources, args: &'a Args) -> Self {
        Self { sources, args }
    }

    fn call(
        &self,
        body: &Body<'_>,
        host: Host<'_>,
        arguments: &BTreeMap<Name, ir::ArgumentValue>,
    ) -> Result<Vec<(Name, Value)>, String> {
        let mut sources = self.sources;
        lang::call(
            body,
            host,
            arguments,
            &mut sources,
            self.args,
            Bounds::WORKFLOW,
        )
        .map_err(|problems| problems.to_string())
    }
}

impl runtime::Bodies for Bodies<'_> {
    fn stack_bytes(&self) -> usize {
        lang::STACK_BYTES
    }

    fn job(
        &self,
        body: &ir::Body,
        keywords: &Map<String, Value>,
        arguments: &BTreeMap<Name, ir::ArgumentValue>,
        target: &mut dyn Target,
    ) -> Result<Vec<(Name, Value)>, String> {
        let body = self::body(&body.file, &body.def, keywords);
        self.call(&body, Host::Job(target), arguments)
    }

    fn final_call(
        &self,
        body: &ir::FinalBody,
        keywords: &Map<String, Value>,
        outputs: &[(Name, Option<usize>)],
        target: &mut dyn Target,
    ) -> Result<Vec<(Name, Value)>, String> {
        let body = self::body(&body.file, &body.def, keywords);
        self.call(&body, Host::Final(target, outputs), &BTreeMap::new())
    }
}
