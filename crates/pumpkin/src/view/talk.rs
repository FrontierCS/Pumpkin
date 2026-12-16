//! Who a run's roles talked to, folded from its log's records one at a time: the roles, with where
//! they ran and how they are routed, the traffic between them, each runner's commands and
//! transfers, and when each lane's model requests were answered.
//!
//! What a sandbox reaches other than by an op or its route, the log doesn't hold, and nor does
//! this.

use std::borrow::Cow;
use std::collections::BTreeMap;

use runtime::{CallOf, CallStart, CallerName, Place, RouteEntry};
use schema::ir::{self, GrantedRole};
use serde::{Deserialize as _, Serialize};
use serde_json::{Value, json};

/// The model upstream, which every role with a route reaches: an end of edges, but no role.
pub(super) const MODEL: &str = "model";

#[derive(Default)]
struct Traffic {
    count: u64,
    bytes: Option<u64>,
    back_bytes: Option<u64>,
}

impl Traffic {
    fn add(&mut self, bytes: Option<u64>, back_bytes: Option<u64>) {
        self.count += 1;
        let sum = |total: Option<u64>, more: Option<u64>| match (total, more) {
            (total, None) => total,
            (total, Some(more)) => Some(total.unwrap_or(0) + more),
        };
        self.bytes = sum(self.bytes, bytes);
        self.back_bytes = sum(self.back_bytes, back_bytes);
    }
}

type Edge<'a> = (Cow<'a, str>, Cow<'a, str>, &'static str);

#[derive(Default)]
struct Edges {
    index: BTreeMap<Edge<'static>, usize>,
    traffic: Vec<Traffic>,
}

impl Edges {
    fn traffic(&mut self, from: &str, to: &str, kind: &'static str) -> &mut Traffic {
        let key = (Cow::Borrowed(from), Cow::Borrowed(to), kind);
        if let Some(&index) = self.index.get(&key) {
            return &mut self.traffic[index];
        }
        let index = self.traffic.len();
        let key = (Cow::Owned(from.to_owned()), Cow::Owned(to.to_owned()), kind);
        self.index.insert(key, index);
        self.traffic.push(Traffic::default());
        &mut self.traffic[index]
    }
}

struct Work {
    kind: Cow<'static, str>,
    label: String,
    from: f64,
    ended: Option<(f64, Value)>,
}

#[derive(Serialize)]
struct Grant {
    from: String,
    to: String,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Job,
    Lease,
    Final,
}

#[derive(Clone, Copy)]
struct GrantId(usize);

enum Call {
    Function(GrantId),
    Final,
}

/// The talk of one run, to which each record of its log is `take`n in order.
pub(super) struct Talk {
    roles: Vec<Value>,
    edges: Edges,
    work: BTreeMap<u64, Vec<Work>>,
    /// The times at which each lane's model requests were answered.
    pub(super) answered: BTreeMap<CallerName, Vec<f64>>,
    /// The times of the answers in `answered` that failed or were not forwarded.
    pub(super) failed: BTreeMap<CallerName, Vec<f64>>,
    reading: Reading,
}

impl Talk {
    /// The talk of a run before its log, with the roles of its `ir`, as placed in `places` and
    /// routed by `routes`, which is `None` where the run's routes are unknown.
    pub(super) fn new(
        ir: &ir::Workflow,
        places: &BTreeMap<String, Place>,
        routes: Option<&BTreeMap<String, Vec<RouteEntry>>>,
    ) -> Self {
        let roles = ir.roles.as_slice();
        let final_target = ir.final_call.target.as_str();
        let mut reading = Reading {
            final_target: final_target.to_owned(),
            ..Reading::default()
        };
        for role in roles {
            let mut grants = role.runtime.granted_roles().peekable();
            if grants.peek().is_none() {
                continue;
            }
            let held = reading.granted.entry(role.name.to_string()).or_default();
            for (name, destination) in grants {
                let (to, kind) = match destination {
                    GrantedRole::Target(target) => (target, Kind::Job),
                    GrantedRole::Runner(session) => (&session.runner, Kind::Lease),
                };
                held.insert(name.to_string(), GrantId(reading.grants.len()));
                reading.grants.push(Grant {
                    from: role.name.to_string(),
                    to: to.to_string(),
                    kind,
                });
            }
        }
        for (index, role) in roles.iter().enumerate() {
            if matches!(role.runtime, ir::Runtime::Agent(_)) {
                reading
                    .agents
                    .insert(CallerName::Agent(index), role.name.to_string());
                reading.grants.push(Grant {
                    from: role.name.to_string(),
                    to: final_target.to_owned(),
                    kind: Kind::Final,
                });
            }
        }
        let routes = |role: &ir::Role| {
            routes.map(|routes| {
                routes
                    .get(role.name.as_str())
                    .map_or(&[][..], Vec::as_slice)
            })
        };
        Self {
            roles: (roles.iter())
                .map(|role| role_json(role, final_target, places, routes(role)))
                .collect(),
            edges: Edges::default(),
            work: BTreeMap::new(),
            answered: BTreeMap::new(),
            failed: BTreeMap::new(),
            reading,
        }
    }

    /// Adds one log `record`.
    pub(super) fn take(&mut self, record: &Value) {
        let at = super::when(record).unwrap_or_default();
        let request = &record["event"]["request"];
        for action in record["actions"].as_array().into_iter().flatten() {
            self.action(at, action, request);
        }
        self.event(at, &record["event"]);
    }

    pub(super) fn role(&self, caller: CallerName) -> Option<&str> {
        self.reading.role(caller)
    }

    pub(super) fn runner(&self, lease: u64) -> Option<&str> {
        Some(&self.reading.lease(lease)?.to)
    }

    pub(super) fn ends(&self, lease: u64) -> Option<(String, String)> {
        let grant = self.reading.lease(lease)?;
        Some((grant.from.clone(), grant.to.clone()))
    }

    pub(super) fn call_ends(&self, job: u64) -> Option<(String, String)> {
        let Call::Function(grant) = self.reading.jobs.get(&job)? else {
            return None;
        };
        let grant = &self.reading.grants[grant.0];
        Some((grant.from.clone(), grant.to.clone()))
    }

    /// The name of the role that the IR declares at `index`.
    pub(super) fn role_at(&self, index: u64) -> Option<String> {
        let role = self.roles.get(usize::try_from(index).ok()?)?;
        role["name"].as_str().map(str::to_owned)
    }
}

#[derive(Default)]
struct Reading {
    agents: BTreeMap<CallerName, String>,
    final_target: String,
    grants: Vec<Grant>,
    granted: BTreeMap<String, BTreeMap<String, GrantId>>,
    jobs: BTreeMap<u64, Call>,
    leases: BTreeMap<u64, GrantId>,
    directions: BTreeMap<(u64, u64), String>,
}

impl Reading {
    fn role(&self, caller: CallerName) -> Option<&str> {
        match caller {
            CallerName::Agent(_) => self.agents.get(&caller).map(String::as_str),
            CallerName::Job(job) => match self.jobs.get(&job)? {
                Call::Function(grant) => Some(&self.grants[grant.0].to),
                Call::Final => Some(&self.final_target),
            },
        }
    }

    fn grant(&self, holder: CallerName, name: &str, kind: Kind) -> Option<GrantId> {
        let &id = self.granted.get(self.role(holder)?)?.get(name)?;
        (self.grants[id.0].kind == kind).then_some(id)
    }

    fn lease(&self, lease: u64) -> Option<&Grant> {
        let grant = self.leases.get(&lease)?;
        Some(&self.grants[grant.0])
    }
}

/// The companion that `request`, a lease's command or copy, names, as words to follow the command
/// or its path in the runner. Nothing for `main`.
fn within(request: &Value) -> String {
    (request["container"].as_str()).map_or(String::new(), |name| format!(" in {name}"))
}

impl Talk {
    fn action(&mut self, at: f64, action: &Value, request: &Value) {
        let lease = action["lease"].as_u64();
        match (action["kind"].as_str().unwrap_or_default(), lease) {
            ("start_lease", Some(lease)) => {
                let (Ok(holder), Some(name)) = (
                    CallerName::deserialize(&action["holder"]),
                    action["grant"].as_str(),
                ) else {
                    return;
                };
                let Some(id) = self.reading.grant(holder, name, Kind::Lease) else {
                    return;
                };
                let grant = &self.reading.grants[id.0];
                self.edges
                    .traffic(&grant.from, &grant.to, "lease")
                    .add(None, None);
                self.reading.leases.insert(lease, id);
            }
            ("run_command", Some(lease)) => {
                let argv = request["argv"].as_array().into_iter().flatten();
                let argv: Vec<&str> = argv.filter_map(Value::as_str).collect();
                if let Some(grant) = self.reading.lease(lease) {
                    self.edges
                        .traffic(&grant.from, &grant.to, "command")
                        .add(None, None);
                }
                let label = argv.join(" ") + &within(request);
                self.started(lease, Cow::Borrowed("command"), label, at);
            }
            ("transfer", Some(lease)) => {
                let direction = action["direction"].as_str().unwrap_or_default();
                if let Some(transfer) = action["transfer"].as_u64() {
                    (self.reading.directions).insert((lease, transfer), direction.to_owned());
                }
                // A put's request names its tree, a get's the path it takes from.
                let from = request["tree"]
                    .as_str()
                    .or_else(|| request["from"].as_str());
                let (from, to) = (from.unwrap_or("?"), request["to"].as_str().unwrap_or("?"));
                // The container qualifies the path in the runner.
                let label = match direction {
                    "get" => format!("{from}{} → {to}", within(request)),
                    _ => format!("{from} → {to}{}", within(request)),
                };
                self.started(lease, Cow::Owned(direction.to_owned()), label, at);
            }
            _ => {
                if let Some(start) = CallStart::read(action) {
                    self.call_started(start, action);
                }
            }
        }
    }

    fn call_started(&mut self, start: CallStart, action: &Value) {
        let CallStart {
            job,
            of,
            caller,
            payload_bytes,
        } = start;
        let call = match of {
            CallOf::Function(name) => {
                let Some(id) =
                    caller.and_then(|caller| self.reading.grant(caller, &name, Kind::Job))
                else {
                    return;
                };
                let grant = &self.reading.grants[id.0];
                self.edges
                    .traffic(&grant.from, &grant.to, "job call")
                    .add(Some(payload_bytes), None);
                Call::Function(id)
            }
            CallOf::Final => {
                let to = &self.reading.final_target;
                if let Some(members) = action["selections"].as_array() {
                    for member in members {
                        if let (Some(from), Some(bytes)) = (
                            member["role"].as_str(),
                            member["selection"]["size"].as_u64(),
                        ) {
                            self.edges
                                .traffic(from, to, "final call")
                                .add(Some(bytes), None);
                        }
                    }
                }
                Call::Final
            }
        };
        self.reading.jobs.insert(job, call);
    }

    fn event(&mut self, at: f64, event: &Value) {
        let lease = event["lease"].as_u64();
        match (event["kind"].as_str().unwrap_or_default(), lease) {
            ("command_ended", Some(lease)) => {
                Self::ended(&mut self.work, lease, "command", at, &event["end"]);
            }
            ("transfer_ended", Some(lease)) => {
                let transfer = event["transfer"].as_u64().unwrap_or(u64::MAX);
                let direction = self
                    .reading
                    .directions
                    .get(&(lease, transfer))
                    .map_or("", String::as_str);
                Self::ended(&mut self.work, lease, direction, at, &event["end"]);
                let bytes = event["end"]["moved"]["bytes"].as_u64();
                let Some(grant) = self.reading.lease(lease) else {
                    return;
                };
                let (from, to) = match direction {
                    "get" => (&grant.to, &grant.from),
                    _ => (&grant.from, &grant.to),
                };
                self.edges.traffic(from, to, "tree").add(bytes, None);
            }
            ("model_answered", _) => {
                // A record of a build that kept no exchanges names no caller.
                let Ok(caller) = CallerName::deserialize(&event["caller"]) else {
                    return;
                };
                let Some(role) = self.reading.role(caller) else {
                    return;
                };
                let kept = &event["kept"];
                let (sent, back) = (
                    kept["request"]["bytes"].as_u64(),
                    kept["response"]["bytes"].as_u64(),
                );
                self.edges
                    .traffic(role, MODEL, "model request")
                    .add(sent, back);
                if event["answer"]["kind"] != "forwarded" || !event["failed"].is_null() {
                    self.failed.entry(caller).or_default().push(at);
                }
                self.answered.entry(caller).or_default().push(at);
            }
            _ => {}
        }
    }
}

impl Talk {
    fn started(&mut self, lease: u64, kind: Cow<'static, str>, label: String, at: f64) {
        self.work.entry(lease).or_default().push(Work {
            kind,
            label,
            from: at,
            ended: None,
        });
    }

    /// Ends the earliest of `lease`'s work of `kind` that runs: a lease's runner runs one command
    /// or transfer at a time.
    fn ended(work: &mut BTreeMap<u64, Vec<Work>>, lease: u64, kind: &str, at: f64, end: &Value) {
        if let Some(work) = work.get_mut(&lease)
            && let Some(work) = work
                .iter_mut()
                .find(|work| work.kind == kind && work.ended.is_none())
        {
            work.ended = Some((at, end.clone()));
        }
    }

    /// The roles, the grants and the edges as the page reads them.
    pub(super) fn json(&self) -> Value {
        let edges = self.edges.index.iter().map(|((from, to, kind), &index)| {
            let traffic = &self.edges.traffic[index];
            json!({
                "from": from,
                "to": to,
                "kind": kind,
                "count": traffic.count,
                "bytes": traffic.bytes,
                "back_bytes": traffic.back_bytes,
            })
        });
        let mut talk = json!({ "roles": self.roles, "grants": self.reading.grants });
        talk["edges"] = Value::Array(edges.collect());
        talk
    }

    /// The commands and transfers of `lease`'s runner so far, with when each began and ended.
    pub(super) fn work_json(&self, lease: u64) -> Value {
        let work = self.work.get(&lease).map_or(&[][..], Vec::as_slice);
        let work: Vec<Value> = (work.iter())
            .map(|work| {
                let (to, end) = work.ended.as_ref().map(|(at, end)| (at, end)).unzip();
                json!({
                    "kind": work.kind,
                    "label": work.label,
                    "from": work.from,
                    "to": to,
                    "end": end,
                })
            })
            .collect();
        Value::Array(work)
    }
}

fn role_json(
    role: &ir::Role,
    target: &str,
    places: &BTreeMap<String, Place>,
    routes: Option<&[RouteEntry]>,
) -> Value {
    let name = role.name.as_str();
    let (kind, has_route, lifetime) = match &role.runtime {
        ir::Runtime::Agent(agent) => ("agent", agent.egress.model.is_some(), None),
        ir::Runtime::Target(target) => (
            "target",
            target.egress.model.is_some(),
            Some(target.lifetime.unwrap_or(ir::TargetLifetime::PerCall)),
        ),
        ir::Runtime::Runner(_) => ("runner", false, None),
    };
    let place = (places.get(name)).map(|Place { provider, class }| format!("{provider}/{class}"));
    let routes = routes.map_or(json!("unknown"), |entries| {
        let entries = entries.iter().map(|entry| {
            let RouteEntry {
                api,
                upstream,
                models,
            } = entry;
            json!({ "api": api, "upstream": upstream, "models": models })
        });
        Value::Array(entries.collect())
    });
    let companions = match &role.runtime {
        ir::Runtime::Runner(runner) => runner.companions.as_slice(),
        _ => &[],
    };
    let mut role = json!({
        "name": name,
        "kind": kind,
        "final_target": name == target,
        "routed": has_route,
        "place": place,
        "routes": routes,
    });
    if let Some(lifetime) = lifetime {
        role["lifetime"] = json!(lifetime);
    }
    if !companions.is_empty() {
        let names = companions.iter().map(|companion| &companion.name);
        role["companions"] = json!(names.collect::<Vec<_>>());
    }
    role
}
