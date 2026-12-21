use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use gateway::IncomingModelRequest;
use route::{Admission, Answer, Headers, Route, Serving, Upstream};
use schema::ir::{Api, ApiRoute, ModelRoute, Name};
use schema::workflow::{ByRole, Sandbox, Workflow};
use stdx::unpoisoned;

use crate::Clock;
use crate::record::Exchange;

/// A role's route as served: each entry of it with the upstream that it reaches.
pub struct Served {
    entries: Vec<(Route, Upstream)>,
    names: Vec<(Name, Api)>,
    failing: Mutex<Option<Failing>>,
}

#[derive(Debug)]
struct Failing {
    since: u64,
    last: (u64, Name, String),
}

impl fmt::Debug for Served {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The upstreams show nothing, as they hold the keys.
        (f.debug_struct("Served").field("names", &self.names)).finish_non_exhaustive()
    }
}

/// The servings of each role's route, with the models that the role's route allows, or why a role's
/// route can't be served: no upstream serves an entry's API, or serves a model that it allows.
pub fn routes(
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

impl Served {
    /// `None` if `servings` is empty.
    pub fn new(servings: &[Serving]) -> Option<Self> {
        let entries = servings.iter().map(|serving| {
            let route = Route::new(serving.api, serving.models.clone(), &serving.headers);
            (
                route,
                Upstream::new(serving.api, &serving.url, &serving.key, serving.read_idle),
            )
        });
        let names = (servings.iter()).map(|serving| (serving.name.clone(), serving.api));
        (!servings.is_empty()).then(|| Self {
            entries: entries.collect(),
            names: names.collect(),
            failing: Mutex::new(None),
        })
    }

    /// Serves one model request, number `number`, with its `exchange` keeping it, as `admission` of
    /// the index of the entry that takes it admits it: `forwarding` is called once if the request
    /// goes upstream, and `answered` once, with the name and API of the entry that took it, if one
    /// did, and the answer. It gives up at `by`, a time on the exchange's clock.
    pub fn serve<'b>(
        &self,
        (number, exchange): (u64, &Exchange<impl Clock>),
        incoming: IncomingModelRequest,
        admission: impl FnOnce(usize) -> Admission<'b>,
        by: Duration,
        forwarding: impl FnOnce(),
        answered: impl FnOnce(Option<&(Name, Api)>, Answer),
    ) {
        let answered = |entry: Option<usize>, answer| {
            let taken = entry.map(|entry| &self.names[entry]);
            if let Some((name, _)) = taken {
                self.bear(number, name, &answer);
            }
            answered(taken, answer);
        };
        let entries = &self.entries;
        let by = (&exchange.clock, by);
        route::serve(
            entries, incoming, admission, by, exchange, forwarding, answered,
        );
    }

    /// Notes, if the route is open, how upstream `name` answered request `number` in what the
    /// provider is failing the sandbox in: a failure extends it, a barred answer leaves it, and any
    /// other answer ends it.
    fn bear(&self, number: u64, name: &Name, answer: &Answer) {
        if self.ended() || matches!(answer, Answer::Barred { .. }) {
            return;
        }
        let mut failing = unpoisoned(self.failing.lock());
        *failing = match failure(answer) {
            Some(how) => {
                let since = failing.as_ref().map_or(number, |failing| failing.since);
                Some(Failing {
                    since,
                    last: (number, name.clone(), how),
                })
            }
            None => None,
        };
    }

    pub fn key_refused_by(&self) -> Option<&Name> {
        let refused = self
            .entries
            .iter()
            .position(|(_, upstream)| upstream.key_was_refused());
        refused.map(|entry| &self.names[entry].0)
    }

    /// Fails with the upstream's reason if the last request it answered while this route was
    /// open failed.
    pub fn failed_last(&self) -> Result<(), String> {
        let failing = unpoisoned(self.failing.lock());
        let failed = failing.as_ref();
        let Some(Failing { since, last }) = failed else {
            return Ok(());
        };
        let (number, name, how) = last;
        Err(format!(
            "the upstream `{name}` failed the agent's last model request, {number} ({how}; \
             failing since request {since}), and the agent exited: a deployment fault, not the \
             agent's result; run it again"
        ))
    }

    /// Ends the route's every exchange in flight and every later one, unless it has ended.
    pub fn end(&self) {
        if self.ended() {
            return;
        }
        for (_, upstream) in &self.entries {
            upstream.shutdown();
        }
    }

    fn ended(&self) -> bool {
        self.entries
            .iter()
            .any(|(_, upstream)| upstream.was_shut_down())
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
        Answer::Forwarded { status, .. } => match status {
            0..=299 | 400 | 405..=407 | 409..=428 | 430..=499 => None,
            300..=399 | 401..=404 | 408 | 429 | 500..=u16::MAX => Some(status.to_string()),
        },
        Answer::Cut { status, reason, .. } => Some(format!("{status}, cut short: {reason}")),
        Answer::Barred { .. } => None,
        Answer::Abandoned { .. } => {
            unreachable!(
                "a request is abandoned only once the route has ended, and `bear` reads no answer then"
            )
        }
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
