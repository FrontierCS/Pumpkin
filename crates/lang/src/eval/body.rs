//! Bodies: a `def` of a loaded file that a host calls during a run, by its file and name, with the
//! arguments that [`crate::call`]'s doc names, on an evaluation of the file of its own, or reads
//! without calling it ([`crate::check`]).
//!
//! A body's file runs as a loaded file does, so a `def` of it gives the same function as in the
//! workflow's evaluation, which is hermetic; what a body must be to be called is
//! [`crate::check`]'s doc's. The host calls the body as starlark-rust's
//! `Evaluator::eval_function` calls a function, with positional and named arguments:
//! <https://github.com/facebook/starlark-rust/blob/85e33edead0189db7a8312005ae8175a30bf155c/starlark/src/eval.rs#L174-L203>.
//!
//! A handle is a value with methods, as a native value of starlark-rust's has them, through a
//! `MethodsBuilder`:
//! <https://github.com/facebook/starlark-rust/blob/85e33edead0189db7a8312005ae8175a30bf155c/starlark/src/values/types/string/methods.rs#L151>.
//! Unlike such a value, a handle holds nothing: its methods reach the host through the
//! evaluation, as a native function of starlark-rust's reaches its embedder's state through
//! `Evaluator::extra_mut`, but typed, where starlark-rust downcasts:
//! <https://github.com/facebook/starlark-rust/blob/85e33edead0189db7a8312005ae8175a30bf155c/starlark/src/eval/runtime/evaluator.rs#L173-L177>.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use schema::ir::{self, AbsolutePath, Argv};
use schema::workflow::body::{Effect, Target, check_return};
use serde::{Serialize, Serializer};

use super::call::{Caller, refusal_inside};
use super::{Evaluation, Purpose};
use crate::builtins::{Call, Takes, origin, place, positional, string};
use crate::problem::{Fault, Problem, count, list};
use crate::syntax::{Def, Misfit, Name, Type};
use crate::value::{self, Budget, Element as _, FileId, Function, Hosted, Key, Span, Text, Value};
use crate::{Label, Loader, json};

/// A `def` of a loaded file, which a host calls by its file and name, and the keyword arguments
/// that the grant gives it, the IR's JSON.
pub struct Body<'b> {
    pub file: &'b Label,
    pub def: &'b str,
    pub keywords: &'b serde_json::Map<String, serde_json::Value>,
}

/// The kind of function that a body is, which decides the handle it takes first.
#[derive(Clone, Copy)]
pub enum BodyKind {
    /// A job's body, which drives the call's target through its `Target`.
    Job,
    /// A now function's body, which proposes effects on the run's state through its `Run`.
    Now,
    /// The final call's body, which drives its target through its `Target`, and which no caller
    /// gives an argument after the submissions.
    Final,
}

/// The host of a call, which the body's handle reaches: a job's target, the run's state, or the
/// final call's target.
pub enum Host<'h> {
    Job(&'h mut dyn Target),
    Now(&'h mut Vec<Effect>),
    /// Each agent in declaration order and the slot of its submitted payload, if any.
    Final(&'h mut dyn Target, &'h [(ir::Name, Option<usize>)]),
}

impl Host<'_> {
    pub(crate) fn kind(&self) -> BodyKind {
        match self {
            Self::Job(_) => BodyKind::Job,
            Self::Now(_) => BodyKind::Now,
            Self::Final(..) => BodyKind::Final,
        }
    }
}

/// A body read against its kind: the kind, its function, and the grant's keywords, each a value
/// that fits the keyword-only parameter it names.
pub(crate) struct Read {
    kind: BodyKind,
    function: Rc<Function>,
    keywords: Vec<(Name, Value)>,
}

impl BodyKind {
    // How a message names a body of this kind.
    fn words(self) -> &'static str {
        match self {
            Self::Job => "a job's body",
            Self::Now => "a now function's body",
            Self::Final => "the final call's body",
        }
    }

    // What gives a body of this kind its keywords, as a message names it.
    fn keywords_from(self) -> &'static str {
        match self {
            Self::Job | Self::Now => "the grant's",
            Self::Final => "the final call's",
        }
    }

    // The refusal of `def`'s keyword-only parameter `keyword`, which has no default and which the
    // call doesn't give.
    fn ungiven(self, def: &str, keyword: &str) -> String {
        match self {
            Self::Job | Self::Final => format!(
                "`{def}` takes the keyword `{keyword}`, which {} `keywords` does not give: give \
                 it, or a default",
                self.keywords_from()
            ),
            Self::Now => format!(
                "`{def}` takes the keyword `{keyword}`, and a now function has no `keywords` to \
                 give it: give it a default, or make it a positional parameter after the \
                 payload, for its caller to give"
            ),
        }
    }

    fn input_error(self, name: &str, input: &crate::syntax::Param) -> Option<String> {
        let annotation = input.annotation.as_ref()?;
        let param = &input.name.text;
        match self {
            Self::Final => Some(format!(
                "`{name}` takes the submissions by role: leave `{param}` unannotated"
            )),
            Self::Job | Self::Now if *annotation != Type::Hosted(Hosted::Payload(())) => {
                Some(format!(
                    "`{name}`'s second parameter is {}, and {} takes the payload second: annotate \
                     `{param}` `Payload`",
                    annotation.describe(),
                    self.words(),
                ))
            }
            Self::Job | Self::Now => None,
        }
    }

    // The handle that a body of this kind takes first, how an annotation writes its type, and the
    // name that a message gives its parameter.
    fn handle(self) -> (Hosted<usize, u64>, &'static str, &'static str) {
        match self {
            Self::Job | Self::Final => (Hosted::Target, "Target", "target"),
            Self::Now => (Hosted::Run, "Run", "run"),
        }
    }
}

fn submission_dict(
    submissions: &[(ir::Name, Option<usize>)],
    at: Span,
    budget: &Budget,
) -> Result<value::Dict, Fault> {
    let mut entries = Vec::with_capacity(submissions.len());
    for (role, slot) in submissions {
        let key = Text::new(role.as_str(), at, budget)?;
        let kind = slot.map_or(value::Kind::None, |slot| {
            value::Kind::Hosted(Hosted::Payload(slot))
        });
        entries.push(value::Entry {
            key: Key::Str(key),
            key_span: at,
            value: Value { kind, span: at },
        });
    }
    value::Dict::new(entries, at, budget)
}

impl<L: Loader> Evaluation<'_, '_, L> {
    /// The body that `body` names, once its file and the files it loads have run, read against
    /// `kind`, as [`crate::check`] has it.
    pub(crate) fn body(&mut self, body: &Body<'_>, kind: BodyKind) -> Result<Read, Vec<Problem>> {
        let text = (self.loader.load(body.file))
            .map_err(|message| Vec::from([Problem::file(body.file, message)]))?;
        self.first(body.file, text)?;
        let function = self.defined(body)?;
        let keywords = self.keywords(&function, body.keywords, kind);
        let mut faults = parameters(&function, kind);
        match keywords {
            Ok(keywords) if faults.is_empty() => {
                return Ok(Read {
                    kind,
                    function,
                    keywords,
                });
            }
            Ok(_) => {}
            Err(more) => faults.extend(more),
        }
        faults.sort_by_key(|fault| fault.at().start);
        Err(faults.into_iter().map(Problem::At).collect())
    }

    /// What the body of `read` returns, called as [`crate::call`] calls it.
    pub(crate) fn returned(
        &mut self,
        read: &Read,
        arguments: &BTreeMap<ir::Name, ir::ArgumentValue>,
    ) -> Result<Vec<(ir::Name, serde_json::Value)>, Fault> {
        let (handle, _, _) = read.kind.handle();
        let at = read.function.def.name.span;
        let input = match &self.purpose {
            Purpose::Call(Host::Final(_, submissions)) => {
                value::Kind::Dict(submission_dict(submissions, at, self.budget)?)
            }
            _ => value::Kind::Hosted(Hosted::Payload(0)),
        };
        let positional = [value::Kind::Hosted(handle), input]
            .into_iter()
            .map(|kind| (at, Value { kind, span: at }))
            .collect();
        let mut keywords: Vec<(&Name, Value)> = (read.keywords.iter())
            .map(|(name, value)| (name, value.clone()))
            .collect();
        keywords.extend(caller_arguments(
            &read.function.def,
            arguments,
            at,
            self.budget,
        )?);
        let call = Call::of(at, positional, keywords, self.budget);
        let returned = self.function(&read.function, &call, Caller::Host)?;
        let def = &read.function.def.name.text;
        let value::Kind::Dict(dict) = &returned.kind else {
            let message = format!(
                "`{def}` returns {}, and a body returns a dict of names to values: return a dict",
                returned.shown()
            );
            return Err(origin(
                Fault::new(returned.span, message),
                "the value",
                &returned,
            ));
        };
        let mut values = Vec::with_capacity(dict.len());
        for entry in dict.iter() {
            let named = match &entry.key {
                Key::Str(key) => ir::Name::try_from(String::from(&**key)),
                Key::Number(_) => Err(format!(
                    "`{}` is no string: key it with a name",
                    entry.key.literal()
                )),
            };
            let name = named.map_err(|problem| {
                let message =
                    format!("a key of the dict that `{def}` returns is no name: {problem}");
                origin(
                    Fault::new(returned.span, message),
                    "the key",
                    &entry.key_value(),
                )
            })?;
            let text = json::encode(&(returned.span, entry.value.clone()), self.budget).map_err(
                |fault| {
                    let note = format!("it is `{name}` of what `{def}` returns, as JSON");
                    fault.note(note, None)
                },
            )?;
            let json = serde_json::from_str(&text).map_err(|error| {
                Fault::new(
                    returned.span,
                    format!("reading the return as JSON failed: {error}"),
                )
            })?;
            values.push((name, json));
        }
        Ok(values)
    }

    // The function that a `def` of the first file, which has run, makes under `body.def`.
    fn defined(&self, body: &Body<'_>) -> Result<Rc<Function>, Vec<Problem>> {
        let globals = &self.tops[FileId::FIRST.0].globals;
        // A global is bound once, so the one that a `def` binds holds its function.
        let made = |value: &Value| match &value.kind {
            value::Kind::Function(function) => {
                (function.module == FileId::FIRST).then(|| Rc::clone(function))
            }
            value::Kind::None
            | value::Kind::Bool(_)
            | value::Kind::Int(_)
            | value::Kind::Float(_)
            | value::Kind::Str(_)
            | value::Kind::List(_)
            | value::Kind::Tuple(_)
            | value::Kind::Dict(_)
            | value::Kind::Builtin(_)
            | value::Kind::Image(_)
            | value::Kind::Module(_)
            | value::Kind::Hosted(_) => None,
        };
        let found = globals
            .get(body.def)
            .and_then(Option::as_ref)
            .and_then(made);
        if let Some(function) = found.filter(|function| function.def.name.text == body.def) {
            return Ok(function);
        }
        let defined: Vec<&str> = (globals.iter())
            .filter_map(|(name, value)| {
                let function = made(value.as_ref()?)?;
                (function.def.name.text == *name).then_some(name.as_str())
            })
            .collect();
        let def = body.def.escape_debug();
        let message = if defined.is_empty() {
            format!("the file defines no function, so not `{def}`: name the file that defines it")
        } else {
            format!(
                "the file defines no function `{def}`: name one of {}",
                list(&defined)
            )
        };
        Err(Vec::from([Problem::file(body.file, message)]))
    }

    // `given`, the keyword arguments that the call of `function` passes, each a value, or the
    // refusals that `crate::check`'s doc names.
    fn keywords(
        &self,
        function: &Function,
        given: &serde_json::Map<String, serde_json::Value>,
        kind: BodyKind,
    ) -> Result<Vec<(Name, Value)>, Vec<Fault>> {
        let def = &*function.def;
        let name = &def.name.text;
        let at = def.name.span;
        let from = kind.keywords_from();
        let mut faults = Vec::new();
        let keyword_only = def
            .params
            .iter()
            .zip(&function.defaults)
            .skip(def.positional);
        for (param, default) in keyword_only.clone() {
            if default.is_none() && !given.contains_key(&param.name.text) {
                let message = kind.ungiven(name, &param.name.text);
                faults.push(Fault::new(param.name.span, message));
            }
        }
        let mut keywords = Vec::new();
        for (keyword, json) in given {
            let Some((param, _)) = (keyword_only.clone()).find(|(p, _)| p.name.text == *keyword)
            else {
                let message = format!(
                    "{from} `keywords` gives `{}`, which is no keyword-only parameter of \
                     `{name}`: remove it",
                    keyword.escape_debug()
                );
                faults.push(Fault::new(at, message));
                continue;
            };
            let value = match json::value_of(json, at, self.budget) {
                Ok(value) => value,
                Err(fault) => {
                    faults.push(fault.note(format!("it is {from} keyword `{keyword}`"), None));
                    continue;
                }
            };
            if let Some(annotation) = &param.annotation {
                match annotation.misfit(&value) {
                    None => {}
                    Some(Misfit::Whole) => {
                        let message = format!(
                            "{from} keyword `{keyword}` can't be {}: `{name}` takes {}",
                            value.shown(),
                            annotation.describe()
                        );
                        faults.push(Fault::new(param.name.span, message));
                        continue;
                    }
                    Some(Misfit::Inside(inside)) => {
                        let whole = format!("{from} keyword `{keyword}`");
                        faults.push(refusal_inside(&inside, &whole, param.name.span));
                        continue;
                    }
                }
            }
            let name = Name {
                text: keyword.clone(),
                span: at,
            };
            keywords.push((name, value));
        }
        if faults.is_empty() {
            Ok(keywords)
        } else {
            Err(faults)
        }
    }
}

pub(super) fn check_reply(value: &Value) -> Result<(), Fault> {
    let invalid = Cell::new(None);
    let reply = Reply {
        value,
        invalid: &invalid,
    };
    check_return(&reply, value.depth()).map_err(|why| {
        // Invalid values have no JSON length. Report the cause if the count stops early.
        Fault::new(value.span, invalid.get().map_or(why, String::from))
    })
}

// The reply writes U+007F as one byte where `json.encode` writes six. Count invalid
// parts too, so type checks are bounded, but let the language explain them on small returns.
struct Reply<'a> {
    value: &'a Value,
    invalid: &'a Cell<Option<&'static str>>,
}

impl Serialize for Reply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let nested = |value| Reply { value, ..*self };
        match &self.value.kind {
            value::Kind::None => serializer.serialize_none(),
            value::Kind::Bool(b) => serializer.serialize_bool(*b),
            value::Kind::Int(n) => serializer.serialize_i64(*n),
            value::Kind::Float(f) if f.is_finite() => serializer.serialize_f64(*f),
            value::Kind::Str(s) => serializer.serialize_str(s),
            value::Kind::List(items) | value::Kind::Tuple(items) => {
                serializer.collect_seq(items.iter().map(nested))
            }
            value::Kind::Dict(dict) => serializer.collect_map(dict.iter().map(|entry| {
                let key = match &entry.key {
                    Key::Str(key) => &**key,
                    Key::Number(_) => {
                        self.invalid.set(Some(
                            "the body's return contains a numeric key: key each dict with strings",
                        ));
                        ""
                    }
                };
                (key, nested(&entry.value))
            })),
            value::Kind::Float(_)
            | value::Kind::Function(_)
            | value::Kind::Builtin(_)
            | value::Kind::Image(_)
            | value::Kind::Module(_)
            | value::Kind::Hosted(_) => {
                self.invalid.set(Some(
                    "the body's return contains a value that JSON cannot encode",
                ));
                serializer.serialize_none()
            }
        }
    }
}

// `arguments`, each the value of the positional parameter after the payload of `def`'s that it
// names, as a keyword argument made at `at`.
fn caller_arguments<'d>(
    def: &'d Def,
    arguments: &BTreeMap<ir::Name, ir::ArgumentValue>,
    at: Span,
    budget: &value::Budget,
) -> Result<Vec<(&'d Name, Value)>, Fault> {
    let caller = def.params.iter().take(def.positional).skip(2);
    let mut bound = Vec::with_capacity(arguments.len());
    for (name, argument) in arguments {
        let Some(param) = caller
            .clone()
            .find(|param| *param.name.text == *name.as_str())
        else {
            let message = format!(
                "`{}` takes no `{name}` after the payload, which its caller gives: give only \
                 those it takes",
                def.name.text
            );
            return Err(Fault::new(at, message));
        };
        let kind = match argument {
            ir::ArgumentValue::Str(text) => value::Kind::Str(Text::new(text, at, budget)?),
            ir::ArgumentValue::Int(int) => value::Kind::Int(*int),
            ir::ArgumentValue::Bool(bool) => value::Kind::Bool(*bool),
        };
        bound.push((&param.name, Value { kind, span: at }));
    }
    Ok(bound)
}

// The refusals of `function`'s positional parameters, against a call of `kind`, that
// `crate::check`'s doc names.
fn parameters(function: &Function, kind: BodyKind) -> Vec<Fault> {
    let def = &*function.def;
    let name = &def.name.text;
    let (handle, written, handle_name) = kind.handle();
    let words = kind.words();
    let (input, parameter) = match kind {
        BodyKind::Job | BodyKind::Now => ("payload", "payload: Payload"),
        BodyKind::Final => ("submissions", "submissions"),
    };
    let positional = &def.params[..def.positional];
    let [first, second, caller @ ..] = positional else {
        let message = format!(
            "`{name}` takes {}, and {words} takes its `{written}` and the {input} first: write \
             `def {name}({handle_name}: {written}, {parameter}, …)`",
            count(positional.len(), "positional parameter"),
        );
        return Vec::from([Fault::new(def.name.span, message)]);
    };
    let mut faults = Vec::new();
    for param in [first, second] {
        if let Some(default) = &param.default {
            let message = format!(
                "`{name}`'s `{}` has a default, and {words} is always given its `{written}` and \
                 the {input}: drop the default",
                param.name.text
            );
            faults.push(Fault::new(default.span, message));
        }
    }
    if let Some(annotation) = &first.annotation
        && *annotation != Type::Hosted(handle.ty())
    {
        let message = format!(
            "`{name}`'s first parameter is {}, and {words} takes its `{written}`: write `def \
             {name}({}: {written}, …)`",
            annotation.describe(),
            first.name.text,
        );
        faults.push(Fault::new(first.name.span, message));
    }
    if let Some(message) = kind.input_error(name, second) {
        faults.push(Fault::new(second.name.span, message));
    }
    for param in caller {
        if let BodyKind::Final = kind {
            let message = format!(
                "`{name}`'s `{}` follows the submissions, and the final call has no caller to give \
                 it: remove it",
                param.name.text
            );
            faults.push(Fault::new(param.name.span, message));
        } else if !matches!(param.annotation, Some(Type::Str | Type::Int | Type::Bool)) {
            let message = format!(
                "`{name}`'s `{}` follows the payload, so its caller gives it: annotate it `str`, \
                 `int` or `bool`",
                param.name.text
            );
            faults.push(Fault::new(param.name.span, message));
        }
    }
    faults
}

#[derive(Clone, Copy)]
pub(crate) enum Method {
    WithRunner,
    Runner(super::runner::RunnerMethod),
    Target(fn(&mut dyn Target, &Name, &Call<'_>) -> Result<value::Kind, Fault>),
    Run(Effect),
}

impl<P, R> Hosted<P, R> {
    pub(crate) fn methods(self) -> Result<&'static [(&'static str, Method)], &'static str> {
        match self {
            Self::Target => Ok(&[
                ("caller", Method::Target(caller)),
                ("capture", Method::Target(capture)),
                ("get", Method::Target(get)),
                ("put", Method::Target(put)),
                ("run", Method::Target(run)),
                ("with_runner", Method::WithRunner),
            ]),
            Self::Runner(_) => Ok(&[
                ("get", Method::Runner(super::runner::RunnerMethod::Get)),
                ("put", Method::Runner(super::runner::RunnerMethod::Put)),
                ("run", Method::Runner(super::runner::RunnerMethod::Run)),
            ]),
            Self::Run => Ok(&[
                ("end_work", Method::Run(Effect::EndWork)),
                ("set_submission", Method::Run(Effect::SetSubmission)),
            ]),
            Self::Payload(_) => {
                Err("pass it to `target.put`, `target.capture` as stdin, or `run.set_submission`")
            }
        }
    }
}

impl Method {
    pub(crate) fn call<L: Loader>(
        self,
        evaluation: &mut Evaluation<'_, '_, L>,
        handle: Hosted<usize, u64>,
        name: &Name,
        call: &Call<'_>,
        depth: usize,
    ) -> Result<Value, Fault> {
        let kind = match self {
            Self::WithRunner => return evaluation.with_runner(call, depth),
            Self::Runner(method) => {
                let Hosted::Runner(lease) = handle else {
                    unreachable!("only a Runner lists a runner method")
                };
                return evaluation.runner_method(lease, method, name, call);
            }
            Self::Target(method) => {
                let Purpose::Call(Host::Job(target) | Host::Final(target, _)) =
                    &mut evaluation.purpose
                else {
                    unreachable!(
                        "a `Target`'s method is called outside a call of a job's or the final \
                         call's body, though only such a call makes a `Target`, and the value it \
                         is in lives no longer than its evaluation"
                    )
                };
                method(&mut **target, name, call)
            }
            Self::Run(effect) => {
                let Purpose::Call(Host::Now(effects)) = &mut evaluation.purpose else {
                    unreachable!(
                        "a `Run`'s method is called outside a call of a now function's body, \
                         though only that call makes a `Run`, and the value it is in lives no \
                         longer than its evaluation"
                    )
                };
                match effect {
                    Effect::EndWork => {
                        positional::<0>(&name.text, Takes::exactly(0), call)?;
                    }
                    Effect::SetSubmission => check_submission_payload(name, call)?,
                }
                effects.push(effect);
                Ok(value::Kind::None)
            }
        }?;
        Ok(Value {
            kind,
            span: call.at,
        })
    }
}

fn put(target: &mut dyn Target, name: &Name, call: &Call<'_>) -> Result<value::Kind, Fault> {
    let [path, payload] = positional::<2>(&name.text, Takes::exactly(2), call)?;
    let path = absolute("`put`'s path", path)?;
    let value::Kind::Hosted(Hosted::Payload(slot)) = payload.1.kind else {
        let message = format!(
            "`put` can't put {}: give it the payload",
            payload.1.kind.describe()
        );
        return Err(origin(
            Fault::new(payload.0, message),
            "the argument",
            &payload.1,
        ));
    };
    target
        .put(&path, slot)
        .map_err(|message| Fault::new(call.at, message))?;
    Ok(value::Kind::None)
}

fn run(target: &mut dyn Target, name: &Name, call: &Call<'_>) -> Result<value::Kind, Fault> {
    let [argv] = positional::<1>(&name.text, Takes::exactly(1), call)?;
    let argv = command_argv(name, argv.0, &argv.1)?;
    target
        .run(&argv)
        .map_err(|message| Fault::new(call.at, message))?;
    Ok(value::Kind::None)
}

fn capture(target: &mut dyn Target, name: &Name, call: &Call<'_>) -> Result<value::Kind, Fault> {
    let given = place(&name.text, &["argv", "stdin"], 1, call)?;
    let argv = given[0]
        .as_ref()
        .ok_or_else(|| Fault::new(call.at, "`capture` needs argv: give it a list of strings"))?;
    let argv = command_argv(name, argv.0, &argv.1)?;
    let stdin = match given[1].as_ref() {
        None => None,
        Some((at, value)) => match value.kind {
            value::Kind::None => None,
            value::Kind::Hosted(Hosted::Payload(slot)) => Some(slot),
            _ => {
                let refused = Fault::new(*at, "`capture` takes a payload or None as stdin");
                return Err(origin(refused, "the argument", value));
            }
        },
    };
    let text = target
        .capture(&argv, stdin)
        .map_err(|message| Fault::new(call.at, message))?;
    Ok(value::Kind::Str(Text::new(&text, call.at, call.budget)?))
}

pub(super) fn command_argv(name: &Name, at: Span, argv: &Value) -> Result<Argv, Fault> {
    let refused = |what: &Value| {
        let message = format!(
            "`{}` can't run {}: give it a list of strings",
            name.text,
            what.kind.describe()
        );
        origin(Fault::new(at, message), "the argument", what)
    };
    let value::Kind::List(items) = &argv.kind else {
        return Err(refused(argv));
    };
    let mut words = Vec::with_capacity(items.len());
    for item in items.iter() {
        let value::Kind::Str(text) = &item.kind else {
            return Err(refused(item));
        };
        words.push(String::from(&**text));
    }
    Argv::try_from(words).map_err(|problem| origin(Fault::new(at, problem), "the argument", argv))
}

fn caller(target: &mut dyn Target, name: &Name, call: &Call<'_>) -> Result<value::Kind, Fault> {
    positional::<0>(&name.text, Takes::exactly(0), call)?;
    let role = target
        .caller()
        .ok_or_else(|| Fault::new(call.at, "the final call has no agent caller"))?;
    Ok(value::Kind::Str(Text::new(role, call.at, call.budget)?))
}

fn get(target: &mut dyn Target, name: &Name, call: &Call<'_>) -> Result<value::Kind, Fault> {
    let [path] = positional::<1>(&name.text, Takes::exactly(1), call)?;
    let path = absolute("`get`'s path", path)?;
    let text = target
        .get(&path)
        .map_err(|message| Fault::new(call.at, message))?;
    Ok(value::Kind::Str(Text::new(&text, call.at, call.budget)?))
}

fn check_submission_payload(name: &Name, call: &Call<'_>) -> Result<(), Fault> {
    let [payload] = positional::<1>(&name.text, Takes::exactly(1), call)?;
    if !matches!(payload.1.kind, value::Kind::Hosted(Hosted::Payload(_))) {
        let message = format!(
            "`set_submission` can't use {}: give it the payload",
            payload.1.kind.describe()
        );
        return Err(origin(
            Fault::new(payload.0, message),
            "the argument",
            &payload.1,
        ));
    }
    Ok(())
}

// The absolute path that `argument`, `what`, gives.
pub(super) fn absolute(what: &str, argument: &(Span, Value)) -> Result<AbsolutePath, Fault> {
    let path = string(what, argument.0, &argument.1)?;
    AbsolutePath::try_from(String::from(path))
        .map_err(|problem| origin(Fault::new(argument.0, problem), "the argument", &argument.1))
}
