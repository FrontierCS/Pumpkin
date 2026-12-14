//! Validate workflow bodies and run them from the sources captured during evaluation.

use std::borrow::Cow;
use std::collections::BTreeMap;

use lang::{Args, Body, BodyKind, Bounds, Label, Loader, Plan, Problems, Recipe, SourceMap};
use placement::{ByProvider, Offer, Placed};
use provider::Role;
use schema::ir::{JsonPointer, Name};
use schema::workflow::{At, ParseError, ParseErrors, Workflow};
use serde_json::{Map, Value};
use worker::{BODY_FUEL, Context, Invocation, Program};

pub struct Task<F, W = Workflow> {
    pub files: F,
    pub workflow: W,
    pub source_map: SourceMap,
    pub plan: Plan,
    pub sources: Sources,
}

#[derive(Debug)]
pub struct Misplaced {
    pub errors: ParseErrors,
    pub source_map: SourceMap,
}

/// A task problem carries its source. An outer failure is a driver limit or setup error.
pub fn load<F: Loader>(
    mut files: F,
    entry: &Label,
    args: &Args,
    recipe: impl Fn(&mut F, &Recipe, &[&str]) -> Vec<String>,
) -> Result<Result<Task<F>, Problems>, String> {
    let mut keeping = Keeping::new(&mut files);
    let plan = match lang::evaluate(entry, &mut keeping, args, Bounds::WORKFLOW) {
        Ok(plan) => plan,
        Err(problems) => return Ok(Err(problems)),
    };
    let sources = keeping.kept();
    let (workflow, source_map) =
        match plan.check(|declared, contexts| recipe(&mut files, declared, contexts)) {
            Ok(checked) => checked,
            Err(problems) => return Ok(Err(problems)),
        };
    worker::check(&workflow, args)?;
    Ok(check(&workflow, sources, args).map(|sources| Task {
        files,
        workflow,
        source_map,
        plan,
        sources,
    }))
}

impl<F> Task<F> {
    pub fn place<P>(
        self,
        offered: BTreeMap<Name, P>,
        offer: impl Fn(&P) -> Offer<'_>,
    ) -> Result<(Task<F, Placed>, ByProvider<P>), Misplaced> {
        match placement::place(self.workflow, offered, offer) {
            Ok((workflow, selected)) => Ok((
                Task {
                    workflow,
                    files: self.files,
                    source_map: self.source_map,
                    sources: self.sources,
                    plan: self.plan,
                },
                selected,
            )),
            Err(errors) => Err(Misplaced {
                errors,
                source_map: self.source_map,
            }),
        }
    }
}

pub fn capacity<P>(
    placed: &Placed,
    providers: &ByProvider<P>,
    mut refused: Vec<ParseError>,
    check: impl Fn(&P, &[Vec<Role>]) -> Result<(), String>,
) -> Result<(), ParseErrors> {
    for (name, provider) in providers.iter() {
        if let Err(why) = check(provider, &crate::sandbox::phases(placed, name)) {
            refused.push(ParseError {
                at: At {
                    ir: JsonPointer::root().token("roles"),
                    source: None,
                },
                message: format!("provider `{name}`: {why}"),
                label: None,
                why: Vec::new(),
                help: Vec::new(),
            });
        }
    }
    ParseErrors::check(refused)
}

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
        if text.len() > worker::MESSAGE_BYTES {
            return Err(format!(
                "`{label}` exceeds the worker source limit of {} bytes",
                worker::MESSAGE_BYTES
            ));
        }
        Ok(text.clone())
    }
}

/// A [`Loader`] that keeps the text of each file that `loader` gives.
pub struct Keeping<'l, L> {
    loader: &'l mut L,
    kept: Sources,
}

impl<'l, L: Loader> Keeping<'l, L> {
    pub fn new(loader: &'l mut L) -> Self {
        Self {
            loader,
            kept: Sources::default(),
        }
    }

    pub fn kept(self) -> Sources {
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
/// The problems of the first body that [`lang::check`] refuses.
pub fn check(workflow: &Workflow, sources: Sources, args: &Args) -> Result<Sources, Problems> {
    for (_, function) in workflow.job_functions() {
        let body = body(&function.body.file, &function.body.def, &function.keywords);
        lang::check(&body, BodyKind::Job, &mut &sources, args, Bounds::WORKFLOW)?;
    }
    let final_call = workflow.final_call();
    let body = body(
        &final_call.body.file,
        &final_call.body.def,
        &final_call.keywords,
    );
    lang::check(
        &body,
        BodyKind::Final,
        &mut &sources,
        args,
        Bounds::WORKFLOW,
    )?;
    Ok(sources)
}

fn body<'b>(file: &'b Label, def: &'b Name, keywords: &'b Map<String, Value>) -> Body<'b> {
    Body {
        file,
        def: def.as_str(),
        keywords,
    }
}

pub struct Bodies<'a> {
    program: Program<'a>,
    args: &'a Args,
}

impl<'a> Bodies<'a> {
    pub fn new(sources: &'a Sources, args: &'a Args) -> Result<Self, String> {
        Ok(Self {
            program: Program::load(sources.texts())?,
            args,
        })
    }
}

impl crate::Bodies for Bodies<'_> {
    fn start(
        &self,
        file: &Label,
        function: &Name,
        keywords: &Map<String, Value>,
        context: Context<'_>,
    ) -> Result<worker::Body<'_>, String> {
        let invocation = Invocation {
            args: Cow::Borrowed(self.args),
            file: file.clone(),
            function: function.clone(),
            keywords: Cow::Borrowed(keywords),
            context,
        };
        self.program.start(&invocation, BODY_FUEL)
    }
}
