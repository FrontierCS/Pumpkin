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

use std::collections::BTreeMap;
use std::time::Duration;

use decision::{AgentOutcome, Caller, Outcome, WorkEnd};
use route::{Answer, Apart, Cut, Headers, Keep, Route, Serving, Upstream};
use schema::ir::{ApiRoute, ModelRoute, Name, Sha256Digest};
use schema::workflow::{AgentId, ByRole, Sandbox, Workflow};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

#[cfg(all(target_os = "linux", feature = "live"))]
mod disk;
mod files;
#[cfg(all(target_os = "linux", feature = "live"))]
mod read;

#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use disk::Directory;
pub(crate) use files::{Service, Storage};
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
                apply_key(outcome, caller, *owner, name)?;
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
fn apply_key(
    outcome: &mut Outcome,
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
    if let Some(agent) = outcome
        .agents
        .iter_mut()
        .find(|agent| Some(agent.agent) == owner)
    {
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

pub(crate) struct Request {
    pub(crate) number: u64,
    pub(crate) task: Task,
}

pub(crate) struct Start {
    body: Box<[u8]>,
    apart: Option<Apart>,
    dropped: Vec<String>,
}

pub(crate) enum Task {
    Start(Start),
    Data(Vec<u8>),
    Finish,
}

impl Task {
    pub(crate) fn bytes(&self) -> u64 {
        match self {
            Self::Start(start) => start.body.len() as u64,
            Self::Data(bytes) => bytes.len() as u64,
            Self::Finish => 0,
        }
    }
}

pub(crate) enum Completion {
    Written,
    Finished { kept: Value, notes: Vec<String> },
}

// The route borrows the codec's buffers. Keep just this turn's bytes until the
// storage worker takes them, and timestamp the observations before that wait.
#[derive(Default)]
pub(crate) struct Capture {
    pub(crate) enabled: bool,
    pub(crate) response: Vec<u8>,
    pub(crate) first: Option<(Duration, Option<Duration>)>,
    // One read can contain several chunks. A storage or downstream pause
    // between decoding two chunks cannot change when their bytes arrived.
    pub(crate) arrival: Option<Duration>,
    pub(crate) request: Option<Start>,
    dropped: Vec<String>,
}

impl Capture {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub(crate) fn at(&mut self, now: Duration) -> impl Keep + '_ {
        Frame {
            now: self.arrival.unwrap_or(now),
            capture: self,
        }
    }
}

struct Frame<'a> {
    now: Duration,
    capture: &'a mut Capture,
}

impl Keep for Frame<'_> {
    fn dropped_headers(&mut self, names: Vec<String>) {
        self.capture.dropped = names;
    }

    fn request(&mut self, body: &[u8], apart: Option<Apart>) {
        if !self.capture.enabled {
            return;
        }
        self.capture.request = Some(Start {
            body: body.into(),
            apart,
            dropped: std::mem::take(&mut self.capture.dropped),
        });
    }

    fn response(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.capture.first.get_or_insert((self.now, None));
            if self.capture.enabled {
                self.capture.response.extend_from_slice(bytes);
            }
        }
    }

    fn first_output(&mut self) {
        let Some((_, output)) = &mut self.capture.first else {
            unreachable!("the route reports output only after the bytes that hold it")
        };
        assert!(output.replace(self.now).is_none());
    }
}

fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}

fn file_name(number: u64, part: &str) -> String {
    format!("{number}.{part}")
}
