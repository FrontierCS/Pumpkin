//! A role's model route as the runtime serves it, and the record's `model/` directory, where each
//! exchange that the route carries is kept.
//!
//! Request number `n` has `model/<n>.request`, its body as it went upstream or, if the route
//! refused it, as its client sent it, and `model/<n>.response`, the answer's bytes as they came; a
//! file that the exchange never wrote isn't there. A body that the route read is kept with its
//! conversation's items and its whole fields, such as a list of tools, each replaced by the digest
//! of its JSON text, which `model/items/<digest>` holds once for every request that sent it. The
//! run log's `model_answered` line says what an exchange kept, so that the
//! body can be rebuilt and checked against the digest of what went upstream.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use decision::{AgentOutcome, Caller, Outcome, WorkEnd};
use route::{Answer, Apart, Cut, Headers, Keep, Route, Serving, Upstream};
use schema::ir::{ApiRoute, ModelRoute, Name, Sha256Digest};
use schema::workflow::{AgentId, ByRole, Sandbox, Workflow};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

#[cfg(all(target_os = "linux", feature = "live"))]
mod disk;
mod files;
#[cfg(all(target_os = "linux", feature = "live"))]
mod read;

#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use disk::{Pending, Written, polled};
pub(crate) use files::Memory;
use files::Storage;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use read::*;

#[derive(Default)]
enum Failing {
    #[default]
    Clear,
    Since {
        first: u64,
        last: u64,
        name: Name,
        how: String,
    },
}

pub(super) fn routes(
    workflow: &Workflow,
    servings: &ByRole<Vec<Serving>>,
) -> Result<ByRole<Vec<Serving>>, String> {
    workflow.by_role(|(role, sandbox)| route((sandbox, workflow.model(role)), servings.get(role)))
}

fn route(
    (sandbox, model): (&Sandbox, Option<&ModelRoute>),
    servings: &[Serving],
) -> Result<Vec<Serving>, String> {
    let Some(route) = model else {
        return Ok(Vec::new());
    };
    let role = &sandbox.name;
    let served = |(index, entry): (usize, &ApiRoute)| {
        let ApiRoute {
            api,
            models,
            request_headers,
            response_headers,
            budget: _,
        } = entry;
        let serving = servings.get(index).filter(|serving| serving.api == *api);
        let Some(serving) = serving else {
            return Err(format!(
                "`{role}` has a model route, but no upstream serves its `{api}` entry: give one, \
                 or remove the `egress.model` of `{role}`'s runtime to run without one"
            ));
        };
        let taken = models.as_slice().iter().map(|model| {
            let Some(upstream_name) = serving.models.get(model) else {
                return Err(format!(
                    "`{role}`'s model route allows `{model}`, which its upstream doesn't serve: \
                     give an upstream that serves every model the route allows"
                ));
            };
            Ok((model.clone(), upstream_name.clone()))
        });
        Ok(Serving {
            name: serving.name.clone(),
            api: *api,
            url: serving.url.clone(),
            key: serving.key.clone(),
            read_idle: serving.read_idle,
            models: taken.collect::<Result<_, String>>()?,
            headers: Headers {
                request: request_headers.clone(),
                response: response_headers.clone(),
            },
        })
    };
    route.as_slice().iter().enumerate().map(served).collect()
}

pub(crate) fn entries(servings: &[Serving]) -> Vec<(Route, Upstream)> {
    servings
        .iter()
        .map(|serving| {
            let route = Route::new(serving.api, serving.models.clone(), &serving.headers);
            (
                route,
                Upstream::new(serving.api, &serving.url, &serving.key, serving.read_idle),
            )
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Failures {
    keys: BTreeMap<(Caller, usize), Refusal>,
    last: BTreeMap<AgentId, Failing>,
}

enum Refusal {
    AfterLock,
    BeforeLock { owner: Option<AgentId>, name: Name },
}

impl Failures {
    pub(crate) fn refuse(
        &mut self,
        caller: Caller,
        owner: Option<AgentId>,
        entry: usize,
        name: &Name,
        locked: bool,
    ) {
        self.keys.entry((caller, entry)).or_insert_with(|| {
            if locked {
                Refusal::AfterLock
            } else {
                Refusal::BeforeLock {
                    owner,
                    name: name.clone(),
                }
            }
        });
    }

    pub(crate) fn refused(&self, caller: Caller, entry: usize) -> bool {
        self.keys.contains_key(&(caller, entry))
    }

    pub(crate) fn answered(&mut self, caller: Caller, number: u64, name: &Name, answer: &Answer) {
        if let Caller::Agent(agent) = caller {
            self.last
                .entry(agent)
                .or_default()
                .answered(number, name, answer);
        }
    }

    pub(crate) fn lock(&mut self, agent: AgentId) {
        self.last.remove(&agent);
    }

    pub(crate) fn apply(&self, outcome: &mut Outcome) -> Result<(), String> {
        for (&(caller, _), refused) in &self.keys {
            if let Refusal::BeforeLock { owner, name } = refused {
                apply_key(Some(outcome), caller, *owner, name)?;
            }
        }
        for agent in &mut outcome.agents {
            if let Some(last) = self.last.get(&agent.agent) {
                last.apply(agent);
            }
        }
        Ok(())
    }
}

// Work calls belong to their agent. A refusal on the final call fails the run.
pub(super) fn apply_key(
    outcome: Option<&mut Outcome>,
    caller: Caller,
    owner: Option<AgentId>,
    name: &Name,
) -> Result<(), String> {
    let (owner, route) = match caller {
        Caller::Agent(agent) => (Some(agent), "the agent's".to_owned()),
        Caller::Job(job) => (owner, format!("job {}'s", job.0)),
    };
    let reason = format!(
        "the upstream `{name}` refused its key, which ended {route} model route: give \
         it a key that it takes, and run again"
    );
    if let Some(agent) = outcome.and_then(|outcome| {
        outcome
            .agents
            .iter_mut()
            .find(|agent| Some(agent.agent) == owner)
    }) {
        agent.route_failure.get_or_insert(reason);
        Ok(())
    } else {
        Err(reason)
    }
}

impl Failing {
    fn answered(&mut self, number: u64, name: &Name, answer: &Answer) {
        if matches!(
            answer,
            Answer::Barred { .. }
                | Answer::Abandoned { .. }
                | Answer::Forwarded {
                    cut: Some(Cut::Cancelled),
                    ..
                }
                | Answer::Refused {
                    cut: Some(Cut::Cancelled),
                    ..
                }
        ) {
            return;
        }
        *self = match failure(answer) {
            Some(how) => {
                let first = match self {
                    Self::Clear => number,
                    Self::Since { first, .. } => *first,
                };
                Self::Since {
                    first,
                    last: number,
                    name: name.clone(),
                    how,
                }
            }
            None => Self::Clear,
        };
    }

    fn apply(&self, agent: &mut AgentOutcome) {
        if let Self::Since {
            first,
            last,
            name,
            how,
        } = self
            && agent.route_failure.is_none()
            && matches!(agent.work_end, WorkEnd::AgentExited(_))
        {
            agent.route_failure = Some(format!(
                "the upstream `{name}` failed the agent's last model request, {last} ({how}; \
                 failing since request {first}), and the agent exited: a deployment fault, not the \
                 agent's result; run it again"
            ));
        }
    }
}

/// How `answer` failed for a reason that isn't its request's: a status that says the deployment
/// can't serve it, such as 401, 429 or 500, or a response cut short, or a refusal with no answer.
/// `None` if it succeeded, or its status says the request was wrong, as 400 does.
fn failure(answer: &Answer) -> Option<String> {
    // The route fixes the path and the deployment the model, so a redirect, a 402 or a 404
    // (`model_not_found`) is the deployment's fault, as are authentication, rate and server errors;
    // the other 4xx are the request's.
    match answer {
        Answer::Forwarded {
            status, cut: None, ..
        } => match status {
            0..=299 | 400 | 405..=407 | 409..=428 | 430..=499 => None,
            300..=399 | 401..=404 | 408 | 429 | 500..=u16::MAX => Some(status.to_string()),
        },
        Answer::Forwarded {
            status,
            cut: Some(reason),
            ..
        } => Some(format!("{status}, cut short: {reason}")),
        Answer::Barred { .. } | Answer::Abandoned { .. } => None,
        Answer::Refused {
            upstream_status: Some(status @ (401 | 403)),
            ..
        } => Some(status.to_string()),
        Answer::Refused {
            upstream_status: Some(status),
            ..
        } => Some(format!("{status}, coded")),
        Answer::Refused {
            upstream_status: None,
            status,
            ..
        } => Some(format!("{status}, no answer")),
    }
}

pub(crate) trait Captured: Keep {
    fn kept(&self) -> Value;
    fn timed(&self) -> Option<(Duration, Option<Duration>)>;
    fn finish(self: Box<Self>) -> Option<String>;
}

pub(crate) fn simulated(
    files: Rc<RefCell<Memory>>,
    number: u64,
    clock: stdx::time::Virtual,
) -> Box<dyn Captured> {
    let storage = files::Simulated {
        clock,
        files,
        items: 0,
    };
    Box::new(Recording::open(storage, number))
}

struct Recording<S: Storage> {
    storage: S,
    first: Option<(Duration, Option<Duration>)>,
    number: u64,
    request: Part<S::File>,
    response: Part<S::File>,
    body: Option<Body>,
    dropped_headers: Vec<String>,
    failed: Option<String>,
}

struct Body {
    bytes: u64,
    sha256: Sha256Digest,
    items: Option<(&'static str, usize)>,
    whole: Vec<&'static str>,
}

impl Body {
    fn of(body: &[u8], items: Option<(&'static str, usize)>, whole: Vec<&'static str>) -> Self {
        Self {
            bytes: body.len() as u64,
            sha256: sha256(body),
            items,
            whole,
        }
    }
}

fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}

struct Part<F> {
    name: &'static str,
    file: Option<F>,
    bytes: u64,
}

impl<F> Part<F> {
    fn append(
        &mut self,
        storage: &impl Storage<File = F>,
        number: u64,
        bytes: &[u8],
        failed: &mut Option<String>,
    ) {
        if bytes.is_empty() || failed.is_some() {
            return;
        }
        let written = match &mut self.file {
            Some(file) => storage.append(file, bytes),
            None => storage
                .create(&file_name(number, self.name))
                .and_then(|made| storage.append(self.file.insert(made), bytes)),
        };
        match written {
            Ok(()) => self.bytes += bytes.len() as u64,
            Err(error) => *failed = Some(format!("{} {error}", self.name)),
        }
    }
}

impl<S: Storage> Recording<S> {
    fn open(storage: S, number: u64) -> Self {
        let part = |name| Part {
            name,
            file: None,
            bytes: 0,
        };
        Self {
            storage,
            first: None,
            number,
            request: part("request"),
            response: part("response"),
            body: None,
            dropped_headers: Vec::new(),
            failed: None,
        }
    }

    /// `body` with its conversation's items and its whole fields replaced by their digests, once
    /// each is kept in `model/items`. `None` if `body` is no JSON object or an item couldn't be
    /// kept, and the body is kept as it is.
    fn kept_apart(&mut self, body: &[u8], apart: Apart) -> Option<(Vec<u8>, Body)> {
        let Ok(Value::Object(mut fields)) = serde_json::from_slice(body) else {
            return None;
        };
        self.storage.prepare_items().ok()?;
        let items = match fields.get_mut(apart.conversation) {
            Some(Value::Array(items)) => {
                for item in items.iter_mut() {
                    *item = self.kept_item(item)?;
                }
                Some((apart.conversation, items.len()))
            }
            _ => None,
        };
        let mut whole = Vec::new();
        for &field in apart.whole {
            if let Some(value) = fields.get_mut(field) {
                *value = self.kept_item(value)?;
                whole.push(field);
            }
        }
        let rest = Value::Object(fields).to_string().into_bytes();
        Some((rest, Body::of(body, items, whole)))
    }

    fn kept_item(&mut self, value: &Value) -> Option<Value> {
        // The body went upstream as `serde_json` writes it, so each item is written alike, and the
        // body rebuilt from the items' text is the body that went.
        let text = value.to_string();
        let digest = sha256(text.as_bytes());
        self.storage.item(self.number, digest.hex(), text).ok()?;
        Some(Value::String(digest.as_str().to_owned()))
    }
}

impl<S: Storage> Captured for Recording<S> {
    /// The `kept` of the exchange's `model_answered` line: `request` and `response`, each present
    /// if the exchange wrote the file and holding its `bytes`. A request that the route read has
    /// also its `body_bytes` and `body_sha256`, those of the whole body as it went upstream;
    /// `items`, the conversation's `field` and `count`; `whole`, the fields kept whole, in their
    /// API's order; and `dropped_headers`.
    fn kept(&self) -> Value {
        let mut kept = json!({});
        for part in [&self.request, &self.response] {
            if part.file.is_some() {
                kept[part.name] = json!({ "bytes": part.bytes });
            }
        }
        if let (Some(body), Some(request)) = (&self.body, kept.get_mut("request")) {
            let Body {
                bytes,
                sha256,
                items,
                whole,
            } = body;
            request["body_bytes"] = json!(bytes);
            request["body_sha256"] = json!(sha256.hex());
            if let Some((field, count)) = items {
                request["items"] = json!({ "field": field, "count": count });
            }
            if !whole.is_empty() {
                request["whole"] = json!(whole);
            }
            if !self.dropped_headers.is_empty() {
                request["dropped_headers"] = json!(self.dropped_headers);
            }
        }
        kept
    }

    /// When the response's first byte arrived, and its first token of output if that began; `None`
    /// if no byte did. Both are times since the run started.
    fn timed(&self) -> Option<(Duration, Option<Duration>)> {
        self.first
    }

    /// The polled driver syncs these files with the next log batch and reports
    /// any sync failures separately from the write failure returned here.
    fn finish(self: Box<Self>) -> Option<String> {
        let parts = [self.request, self.response].into_iter();
        let files = parts.filter_map(|part| part.file);
        self.storage.queue_sync(files);
        self.failed
    }
}

fn file_name(number: u64, part: &str) -> String {
    format!("{number}.{part}")
}

impl<S: Storage> Keep for Recording<S> {
    fn dropped_headers(&mut self, names: Vec<String>) {
        self.dropped_headers = names;
    }

    fn request(&mut self, body: &[u8], apart: Option<Apart>) {
        let unsplit = || (Cow::Borrowed(body), Body::of(body, None, Vec::new()));
        let (kept, read) = (apart.and_then(|apart| self.kept_apart(body, apart)))
            .map_or_else(unsplit, |(rest, read)| (Cow::Owned(rest), read));
        self.body = Some(read);
        self.request
            .append(&self.storage, self.number, &kept, &mut self.failed);
    }

    fn response(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() && self.first.is_none() {
            self.first = Some((self.storage.now(), None));
        }
        self.response
            .append(&self.storage, self.number, bytes, &mut self.failed);
    }

    fn first_output(&mut self) {
        let Some((first_byte, None)) = self.first else {
            unreachable!(
                "the route told the stream's output began before any of its bytes, or twice, \
                 though it tells it once at most, after the bytes that hold it (`Keep`)"
            )
        };
        self.first = Some((first_byte, Some(self.storage.now())));
    }
}
