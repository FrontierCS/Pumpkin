//! The driver records each event and the decision core's response before it
//! performs the requested actions. The core has no clock, so the driver sends
//! a tick when a deadline falls between events.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::thread::{self, Scope};
use std::time::Duration;
use std::{io, iter, mem, panic};

use carrier::Dialer;
use decision::{Action, Caller, Core, Event, JobId, LeaseId, OpId, Outcome, Request};
use gateway::{Arrival, RefusedOp, Trees};
use placement::{ByProvider, Placed};
use provider::{Provider, Reservation, RunTag, UnixTime};
use route::Serving;
use schema::ir::{Label, ModelName};
use schema::sandbox::op::{LeaseStatusReply, OpReply};
use schema::workflow::{AgentId, ByRole, RoleId, TargetId, Workflow};
use stdx::Context;
use stdx::time::Clock as _;

mod agent;
mod body;
mod budget;
mod call;
mod child;
mod host;
mod interruption;
mod lease;
mod model;
mod op;
mod price;
mod record;
mod relay;
mod routes;
mod sandbox;
mod scoped;
mod shared;
mod start;

use agent::Agent;
pub use body::Bodies;
use budget::Budget;
pub use budget::{Budgets, budgets};
use child::{Message, Report};
pub use decision::hard_end;
pub use host::System;
use host::{Clock, Host, Inbox};
pub use interruption::{Signal, Stopped};
pub use log::{
    AgentEnd, AgentSpan, CallEnd, CallOf, CallSpan, CallStart, CallerName, Closed, Cost, Direction,
    DriverUse, JobUse, LeaseSpan, LogFold, ModelUse, Part, Place, PlaceUse, Priced, Progress,
    Readout, Sandbox, SandboxStart, SharedSpan, StartPhase, StartedOver, TakenLine, Tokens,
    TokensCost, Unread, Used, Work, returned_values,
};
use log::{Entry, Log, Targeted};
use model::Served;
use op::{Unanswered, accepts, request};
pub use price::TokenPrices;
use record::{Active, Payloads, log};
pub use record::{
    BUILD, Build, Ending, KeptPart, KeptRequest, ReadError, Reaped, Record, RouteEntry, Writer,
    left_nothing, minted, named, new_id, writer,
};
pub use sandbox::fits;
use sandbox::{Capable, Published, Sandboxes, capable};

// Bound the delay before an idle driver notices a stop signal.
const LOOK: Duration = Duration::from_millis(50);

/// What a run's record holds beyond its workflow: the arguments that started the run, what each
/// model's tokens cost, and the text of each file that the workflow's evaluation read, by its
/// label.
#[derive(Clone, Copy)]
pub struct Recorded<'a> {
    pub args: &'a [String],
    pub operator_args: Option<&'a [String]>,
    pub prices: &'a BTreeMap<ModelName, TokenPrices>,
    pub sources: &'a BTreeMap<Label, String>,
}

/// The upstreams that serve each role's model route, one for each entry in the route's order, and
/// the budgets that bound what the roles spend through them ([`budgets`]).
pub struct ModelRoutes<'s> {
    pub servings: &'s ByRole<Vec<Serving>>,
    pub budgets: Budgets,
}

/// A run whose providers have reserved room for it and whose record exists, ready to
/// [`execute`](Run::execute).
pub struct Run<'r, H> {
    host: &'r H,
    placed: Placed,
    providers: ByProvider<&'r dyn Provider>,
    capable: Capable<'r>,
    routes: ByRole<Vec<Serving>>,
    budgets: Budgets,
    prices: &'r BTreeMap<ModelName, TokenPrices>,
    id: RunTag,
    // Drop reservations before unlocking the record, even if setup fails after prepare.
    _reserved: ByProvider<Reservation>,
    record: Active,
}

impl<'r, H: Host> Run<'r, H> {
    /// Reserves room on each provider, then begins the record under `runs`, so that a run that
    /// doesn't fit leaves no record.
    ///
    /// # Errors
    ///
    /// Fails, before any record is made, if a role's route has no serving, a provider can't
    /// reserve, `runs` isn't safe from other users, or `id` is taken.
    pub fn prepare(
        host: &'r H,
        placed: Placed,
        providers: ByProvider<&'r dyn Provider>,
        runs: &Path,
        id: RunTag,
        models: ModelRoutes<'_>,
        recorded: Recorded<'r>,
    ) -> Result<Self, String> {
        let ModelRoutes { servings, budgets } = models;
        let routes = model::routes(placed.workflow(), servings)?;
        let capable = capable(&placed, &providers)?;
        let reserved = placed.by_provider(|name| {
            let phases = sandbox::phases(&placed, name);
            (providers.get(name).reserve(&id, &phases))
                .context(format_args!("reserving on provider `{name}`"))
        })?;
        let record = Active::begin(runs, &id, placed.workflow(), recorded)?;
        Ok(Self {
            host,
            placed,
            providers,
            capable,
            routes,
            budgets,
            prices: recorded.prices,
            id,
            _reserved: reserved,
            record,
        })
    }

    pub fn id(&self) -> &str {
        self.id.as_str()
    }

    /// Runs the workflow to its outcome and writes `outcome.json`, whichever way it ends, before it
    /// releases each provider's reservation and the record's lock. The run ends with none of its
    /// sandboxes left, or fails. `started` is called once, when the run can start its first sandbox
    /// and before its clock starts. `used` is called once, after its last act, for `outcome.json`.
    pub fn execute(
        self,
        sandboxd: &Path,
        dialer: &Dialer,
        bodies: &dyn Bodies,
        started: impl FnOnce() -> Result<(), String>,
        used: impl FnOnce() -> DriverUse,
    ) -> Result<Outcome, Stopped> {
        let report = self
            .run_on(sandboxd, dialer, bodies, started)
            .unwrap_or_else(|error| log::Report {
                outcome: Err(error),
                usage: None,
            });
        self.record.outcome(self.placed.workflow(), report, used)
    }

    fn run_on(
        &self,
        sandboxd: &Path,
        dialer: &Dialer,
        bodies: &dyn Bodies,
        started: impl FnOnce() -> Result<(), String>,
    ) -> Result<log::Report, Stopped> {
        let host = self.host;
        self.record
            .providers(&self.placed, &self.providers, &self.routes, self.prices)?;
        let (published, published_assets) = Published::create(
            &self.id,
            &self.providers,
            &self.placed,
            &self.capable,
            sandboxd,
            dialer,
            &self.record,
        )?;
        // A run interrupted as it publishes never starts, so nothing tells of a start that the
        // signal then undoes.
        interruption::check()?;
        started()?;
        let clock = host.start();
        let unix = UnixTime::of(clock.realtime())?;
        let inbox = clock.inbox();
        let sandboxes = Sandboxes::<H>::new(
            published,
            self.id.clone(),
            &self.placed,
            &self.record,
            inbox.sender(),
        );
        let log = Log::create(clock.clone(), &self.record, published_assets)?;
        let (core, actions) = Core::start(&self.placed);
        let mut runtime = Runtime {
            placed: &self.placed,
            teardown_due: core.teardown_due(),
            final_start_due: core.final_start_due(),
            hard_end: core.hard_end(),
            routes: &self.routes,
            served: BTreeMap::new(),
            budgets: budget::unspent(&self.budgets),
            record: &self.record,
            sandboxes: &sandboxes,
            bodies,
            clock,
            log,
            payloads: Payloads::create(&self.record)?,
            agents: BTreeMap::new(),
            starting: BTreeMap::new(),
            residents: BTreeMap::new(),
            unanswered: BTreeMap::new(),
            waiting: BTreeMap::new(),
            next_op: 0,
            next_model_request: 0,
            held_at_lock: BTreeSet::new(),
            jobs: BTreeMap::new(),
            leases: BTreeMap::new(),
            pending: VecDeque::new(),
            inbox,
            held: VecDeque::new(),
        };
        let mut outcome = runtime.drive(unix, core, actions);
        // In-flight exchanges have ended, so each route has its final status.
        let keyed = runtime.routes_held(&mut outcome);
        let outcome = failed_also(failed_also(outcome, keyed), runtime.sweep());
        Ok(runtime.log.finish(&self.record, outcome))
    }
}

impl Tokens {
    fn add(&mut self, usage: &route::Usage) {
        self.reported += 1;
        self.input += usage.input_tokens;
        self.output += usage.output_tokens;
        if let Some(cached) = usage.cached_tokens {
            *self.cached.get_or_insert(0) += cached;
        }
        if let Some(written) = usage.cache_write_tokens {
            *self.cache_write.get_or_insert(0) += written;
        }
        if let Some(reasoning) = usage.reasoning_tokens {
            *self.reasoning.get_or_insert(0) += reasoning;
        }
    }
}

fn failed_also<T, E: Failure>(outcome: Result<T, E>, then: Result<(), String>) -> Result<T, E> {
    match (outcome, then) {
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(error)) => Err(E::from(error)),
        (Err(stopped), Err(error)) => Err(stopped.and(&error)),
    }
}

trait Failure: From<String> {
    fn and(self, error: &str) -> Self;
}

impl Failure for String {
    fn and(self, error: &str) -> Self {
        format!("{self}; {error}")
    }
}

// A call: its thread's orders, and what the run knows of the role that runs it.
struct Called {
    orders: Sender<Message<crate::relay::Order>>,
    // By when what the call left is collected, as a time since the run started, and its leases'
    // at the latest.
    collect: Duration,
    // The trees of the call's sandbox that its last op came with; a transfer takes them.
    trees: Option<Trees>,
    // The role that runs the call, whose model route serves once the call's command or body
    // starts.
    target: TargetId,
    instance: u32,
    owner: Option<AgentId>,
    // How many of the call's model requests its route has barred for a spent model budget.
    model_requests_over_budget: u64,
}

enum Asked {
    Agent(AgentId, Unanswered),
    Job(JobId),
    Body(JobId, scoped::Waiting),
}

struct Runtime<'r, H: Host> {
    placed: &'r Placed,
    // The core's deadlines, as times since the run started: by when the agents' and the work
    // targets' sandboxes are collected, by when the final call's body starts, and the hard end.
    teardown_due: Duration,
    final_start_due: Duration,
    hard_end: Duration,
    routes: &'r ByRole<Vec<Serving>>,
    // The model routes of the callers whose roles have one.
    served: BTreeMap<Caller, Arc<Served>>,
    budgets: BTreeMap<RoleId, Budget<'r>>,
    record: &'r Active,
    sandboxes: &'r Sandboxes<'r, H>,
    bodies: &'r dyn Bodies,
    clock: H::Clock,
    log: Log<H::Clock>,
    payloads: Payloads,
    agents: BTreeMap<AgentId, Agent<H::Clock>>,
    // Whether teardown was requested before setup handed over the session or disposed of it.
    starting: BTreeMap<AgentId, bool>,
    residents: BTreeMap<TargetId, shared::Resident<'r, H>>,
    // The ops given to the core that it hasn't replied to: at most one of each sandbox's, whose
    // session hands out an op only once the one before it has been answered.
    unanswered: BTreeMap<OpId, Asked>,
    waiting: BTreeMap<LeaseId, scoped::Waiter>,
    next_op: u64,
    next_model_request: u64,
    // The callers whose routes had no key refused when their agent locked its output.
    held_at_lock: BTreeSet<Caller>,
    jobs: BTreeMap<JobId, Called>,
    leases: BTreeMap<LeaseId, Sender<Message<lease::Order>>>,
    // Events known already, which the loop gives the core before it waits on its inbox.
    pending: VecDeque<(Duration, Event)>,
    inbox: <H::Clock as Clock>::Inbox<Input<H::Clock>>,
    // What reaches the host once the core's tick is due goes to the core after the tick.
    held: VecDeque<Input<H::Clock>>,
}

enum Input<C> {
    Prepared(AgentId, Result<Box<Agent<C>>, String>),
    Launched(AgentId, Duration, Result<(), String>),
    Agent(AgentId, Duration, Arrival),
    Shared(TargetId, Duration, Arrival),
    Child(Report),
    Logged(Entry),
}

impl<C> Input<C> {
    // Setup and a successful launch have no core event; arrivals carry their own times.
    fn reached(&self) -> Option<Duration> {
        match self {
            Self::Launched(_, at, Err(_))
            | Self::Agent(_, at, _)
            | Self::Shared(_, at, _)
            | Self::Child(
                Report::Event(at, _)
                | Report::CallEnded { at, .. }
                | Report::Op { at, .. }
                | Report::Model { at, .. },
            ) => Some(*at),
            Self::Prepared(..)
            | Self::Launched(_, _, Ok(()))
            | Self::Child(Report::Undeleted(_))
            | Self::Logged(_) => None,
        }
    }
}

impl<'r, H: Host + 'r> Runtime<'r, H> {
    fn workflow(&self) -> &'r Workflow {
        self.placed.workflow()
    }

    fn drive(
        &mut self,
        unix: UnixTime,
        mut core: Core<'_>,
        actions: Vec<Action>,
    ) -> Result<Outcome, Stopped> {
        self.log
            .start(self.workflow(), unix, self.hard_end, &actions)?;
        // Every thread ends before the sweep: a sandbox that one made after the sweep's list would
        // outlive the run.
        let end = thread::scope(|scope| {
            let end = match self.turns(scope, &mut core, actions) {
                Err(stopped) => {
                    // Before the stop begins, so that the log tells how long it took.
                    let noted = match &stopped {
                        Stopped::Interrupted(_) => {
                            self.log.entry(Entry::Note(format!("the run {stopped}")))
                        }
                        Stopped::Failed(_) => Ok(()),
                    };
                    let stopped = failed_also(Err(stopped), noted);
                    failed_also(stopped, self.stop_agents(scope))
                }
                end => end,
            };
            self.stop_children();
            // Each route is ended once the core stops allowing its model requests, unless the run
            // ended first: this ends them then. The scope's end still waits on their exchanges,
            // within the upstreams' bounds and the responses' deadlines.
            self.end_routes(None);
            end
        });
        // Only the core's end drains the inbox into the core: after a failure of the runtime's
        // own, such as a record it couldn't write, or an interruption, the core may still be
        // taking ops, and would decide on ones that nothing acts on; the run log still takes what
        // the run's children noted and deleted as they stopped.
        match end {
            Ok(end) => failed_also(end.map_err(Stopped::Failed), self.drain(&mut core)),
            Err(stopped) => failed_also(Err(stopped), self.settle()),
        }
    }

    fn turns<'s>(
        &mut self,
        scope: &'s Scope<'s, 'r>,
        core: &mut Core<'_>,
        mut actions: Vec<Action>,
    ) -> Result<Result<Outcome, String>, Stopped> {
        loop {
            if let Some(end) = self.perform(scope, core, actions)? {
                return Ok(end);
            }
            let (at, event) = self.next_event(scope, core)?;
            // The decision is recorded below, before it is carried out at the top of the next turn.
            let locking = match &event {
                Event::OpArrived {
                    caller: Caller::Agent(agent),
                    ..
                } if !core.output_locked(*agent) => Some(*agent),
                _ => None,
            };
            actions = core.handle(at, event.clone());
            // A call's route is open from its command's or its body's start, as the agent's is
            // from the run's.
            if let Event::CallStarted { job } = event {
                let caller = Caller::Job(job);
                self.serve(caller);
                // A job admitted before its agent locked its output may start during the grace.
                if self.served.contains_key(&caller)
                    && self
                        .owner(caller)
                        .is_some_and(|agent| core.output_locked(agent))
                {
                    self.held_at_lock.insert(caller);
                }
            }
            // The keys' refusals are read as the core locks the output, before the record of it
            // is written, so that a refusal heard after the lock counts against neither the agent
            // nor the run.
            if let Some(agent) = locking.filter(|id| core.output_locked(*id)) {
                let held = self
                    .served
                    .iter()
                    .filter_map(|(&caller, served)| {
                        (self.owner(caller) == Some(agent) && served.key_refused_by().is_none())
                            .then_some(caller)
                    })
                    .collect::<Vec<_>>();
                self.held_at_lock.extend(held);
            }
            let receipt = self.receipt(core, &event);
            self.log.event(self.workflow(), at, &event, &actions)?;
            if let Some((job, reply)) = receipt {
                self.answer_body(job, reply);
            }
            // A route ends as the core stops allowing its model requests, the agent's at the work
            // phase's end, a call's at its timeout or its report, before the core's actions are
            // performed: its exchanges in flight then end while the agent's teardown, if the
            // actions hold it, still needs the agent's session. The event that first stops the
            // agent's ends the work phase or the run, so its record lists the agent's teardown or
            // the run's abandon, and is written before the route ends too.
            self.end_routes(Some((core, at)));
        }
    }

    fn launched(&mut self, id: AgentId, at: Duration) -> Result<(), String> {
        if self.agents.get_mut(&id).is_some_and(Agent::record_start) {
            self.log.entry(Entry::AgentLaunched(id, at))?;
        }
        Ok(())
    }

    fn next_event<'s>(
        &mut self,
        scope: &'s Scope<'s, 'r>,
        core: &Core<'_>,
    ) -> Result<(Duration, Event), Stopped> {
        interruption::check()?;
        if let Some(event) = self.pending.pop_front() {
            return Ok(event);
        }
        let due = core.tick_due();
        loop {
            let input = self.held.pop_front().or_else(|| {
                // Waited in slices, so that a signal ends the wait within `LOOK`.
                let slice = due.min(self.clock.now().saturating_add(LOOK));
                self.inbox.wait(slice)
            });
            // Before what arrived is taken, so that the core takes nothing once a signal has come.
            if let Err(stopped) = interruption::check() {
                if let Some(input) = input {
                    self.held.push_front(input);
                }
                return Err(stopped);
            }
            let Some(input) = input else {
                if self.clock.now() < due {
                    continue;
                }
                return Ok((self.clock.now(), Event::Tick));
            };
            // Once the tick's time has come, what reaches the host is stamped at or after it, so
            // taking what came first ends, however much the agent sends that the core doesn't
            // wait on. What reached the host before that time is in the inbox by then, but for
            // an input whose sender was preempted between stamping and sending it, which may
            // come after the tick, an event then counting at the tick's time, as the core's
            // clock doesn't go back. Each due tick ends a phase or the run, so the input held
            // goes on after it.
            if let Some(reached) = input.reached().filter(|at| *at >= due) {
                let now = self.clock.now();
                self.held.push_front(input);
                // A busy driver may hold a peer's timely op behind an earlier grace expiry.
                // Advance only to that expiry before dispatching the older observation.
                return Ok((if reached < now { due } else { now }, Event::Tick));
            }
            if let Some(event) = self.arrived(Some(scope), core, input)? {
                return Ok(event);
            }
        }
    }

    fn arrived<'s>(
        &mut self,
        scope: Option<&'s Scope<'s, 'r>>,
        core: &Core<'_>,
        input: Input<H::Clock>,
    ) -> Result<Option<(Duration, Event)>, String> {
        let (id, at, arrival) = match input {
            Input::Prepared(id, agent) => {
                self.prepared(scope, id, agent)?;
                return Ok(None);
            }
            Input::Launched(id, at, result) => {
                match result {
                    Ok(()) => self.launched(id, at)?,
                    Err(reason) => return Ok(Some((at, Event::AgentFailed { agent: id, reason }))),
                }
                return Ok(None);
            }
            Input::Agent(id, at, arrival) => {
                // An op or exit can beat the launch worker's confirmation into the inbox.
                if !matches!(arrival, Arrival::Ended { .. }) {
                    self.launched(id, at)?;
                }
                (id, at, arrival)
            }
            Input::Shared(target, at, arrival) => {
                let event = self.residents.get_mut(&target).and_then(|resident| {
                    let reason = resident.arrival(at, arrival)?;
                    resident.fail(target, at, reason)
                });
                return Ok(event.map(|event| (at, event)));
            }
            Input::Child(report) => return self.report(scope, core, report),
            Input::Logged(entry) => {
                self.count(&entry);
                return self.log.entry(entry).map(|()| None);
            }
        };
        // Ops are taken as usual even once the agent's session has closed: the core has ended the
        // work phase, or the run, by then, so it refuses each, and the run log notes that the
        // answer wasn't sent.
        let event = match arrival {
            Arrival::Op(incoming) => {
                let (request, unanswered) = request(incoming);
                Some(self.op(Asked::Agent(id, unanswered), request))
            }
            Arrival::Refused(refused) => {
                self.refuse(id, refused, core.agent_due(id))?;
                None
            }
            // With no agent, the core waits on neither. The loop tears the agent down in the batch
            // that hears of its end, or of its command's failed start, so whatever of the
            // session's it takes after that batch comes here, such as its command's exit as the
            // teardown's freeze kills it, its end as the teardown drops it, or the exit of a
            // command whose start failed at its deadline as the sandbox said it started. So
            // does the end of a session that the start path dropped after its set-up failed.
            Arrival::Exited { process, status } => {
                (self.agents.get_mut(&id)).and_then(|agent| agent.exited(id, process, status))
            }
            Arrival::Ended { reason } => {
                let failed = (self.agents.get_mut(&id)).and_then(|agent| agent.ended(&reason));
                match (failed, scope) {
                    (Some(reason), Some(scope)) => {
                        self.lose_agent(scope, id, reason)?;
                        None
                    }
                    (Some(reason), None) => Some(Event::AgentFailed { agent: id, reason }),
                    (None, _) => None,
                }
            }
            Arrival::ModelRequest(incoming) => {
                self.model_request(scope, core, (Caller::Agent(id), at), incoming)?;
                None
            }
        };
        Ok(event.map(|event| (at, event)))
    }

    fn op(&mut self, asked: Asked, request: Request) -> Event {
        let op = OpId(self.next_op);
        self.next_op += 1;
        let caller = match asked {
            Asked::Agent(id, _) => Caller::Agent(id),
            Asked::Job(job) | Asked::Body(job, _) => Caller::Job(job),
        };
        self.unanswered.insert(op, asked);
        Event::OpArrived {
            op,
            caller,
            request,
        }
    }

    fn refuse(&mut self, id: AgentId, refused: RefusedOp, by: Duration) -> Result<(), String> {
        self.log.refused(Caller::Agent(id), &refused)?;
        let what = "the refusal of an op whose payload was over the agent's limit";
        self.answer(id, what, by, |agent, by| agent.refuse(refused, by))
    }

    // Takes what the threads sent before they ended, so that each op that still arrived is
    // refused by the core and recorded.
    fn drain(&mut self, core: &mut Core<'_>) -> Result<(), String> {
        while let Some(input) = self.held.pop_front().or_else(|| self.inbox.take()) {
            let Some((at, event)) = self.arrived(None, core, input)? else {
                continue;
            };
            let actions = core.handle(at, event.clone());
            self.log.event(self.workflow(), at, &event, &actions)?;
            for action in actions {
                match action {
                    Action::Reply { op, reply } => self.reply(op, reply, core)?,
                    // A type excluding these actions here would split the core's actions by the
                    // run's phase.
                    other @ (Action::StartAgents
                    | Action::StartFinalCall { .. }
                    | Action::StartCall { .. }
                    | Action::StopCall { .. }
                    | Action::StartLease { .. }
                    | Action::RunCommand { .. }
                    | Action::Transfer { .. }
                    | Action::CloseLease { .. }
                    | Action::TearDownShared { .. }
                    | Action::TearDownAgent { .. }
                    | Action::Finish { .. }
                    | Action::Abandon) => {
                        unreachable!(
                            "the core asked for {other:?} once it had ended the run, though \
                             after `Finish` or `Abandon` it only refuses the ops that still \
                             arrive, as `Action::Finish` and `Action::Abandon` say"
                        )
                    }
                }
            }
        }
        Ok(())
    }

    #[expect(clippy::too_many_lines, reason = "one arm per action")]
    fn perform<'s>(
        &mut self,
        scope: &'s Scope<'s, 'r>,
        core: &Core<'_>,
        actions: Vec<Action>,
    ) -> Result<Option<Result<Outcome, String>>, Stopped> {
        let mut end = None;
        for action in actions {
            match action {
                Action::StartAgents => self.start_agents(scope)?,
                Action::Reply { op, reply } => self.reply(op, reply, core)?,
                Action::StartFinalCall {
                    job,
                    selections,
                    timeout,
                } => self.start_final_call(scope, job, selections, timeout)?,
                Action::StartCall {
                    job,
                    function,
                    payload,
                    arguments,
                    timeout,
                } => {
                    let call = (&payload, arguments);
                    self.start_call(scope, core, job, function, call, timeout)?;
                }
                Action::StopCall { job } => self.stop_job(job),
                Action::StartLease {
                    lease,
                    holder,
                    grant,
                    instance,
                    start_by,
                    life,
                } => {
                    let start = (lease, instance, start_by, life);
                    self.start_lease(scope, core, start, (holder, grant))?;
                }
                Action::RunCommand {
                    lease,
                    command,
                    container,
                    argv,
                    timeout,
                } => {
                    let run = lease::Run {
                        command,
                        container,
                        argv,
                        timeout,
                        required_output: self.waiting.contains_key(&lease),
                    };
                    self.send_lease(lease, Message::Order(lease::Order::Run(run)));
                }
                Action::Transfer {
                    lease,
                    holder,
                    transfer: number,
                    container,
                    direction,
                    max_bytes,
                } => {
                    let holder = self.holder_trees(lease, holder);
                    let transfer = lease::Transfer {
                        number,
                        container,
                        direction,
                        max_bytes,
                        holder,
                    };
                    let order = lease::Order::Transfer(transfer);
                    self.send_lease(lease, Message::Order(order));
                }
                Action::CloseLease { lease } => self.send_lease(lease, Message::Stop),
                Action::TearDownAgent { agent } => self.tear_down_agent(scope, agent)?,
                Action::TearDownShared { target } => {
                    if let Some(resident) = self.residents.get_mut(&target) {
                        resident.close(self.clock.now());
                    }
                }
                // Only a reply can follow `Finish` or `Abandon` in its batch: the refusal of an op
                // taken at the hard end, by which its answer was due, so `answer` notes it unsent,
                // and the op ends with the agent's sandbox, which the run's end deletes.
                Action::Finish { outcome } => end = Some(Ok(outcome)),
                Action::Abandon => {
                    end = Some(Err(format!(
                        "the run was still going at its hard end, {} s after it started: \
                         expected it to end within its deadline, its finalize grace, its final \
                         call's timeout and its sandboxes' startups",
                        self.hard_end.as_secs()
                    )));
                }
            }
        }
        Ok(end)
    }

    fn reply(&mut self, op: OpId, reply: OpReply, core: &Core<'_>) -> Result<(), String> {
        // A type tying the reply to its op would carry the gateway's `IncomingOp` through the
        // core, which does no I/O.
        let Some(asked) = self.unanswered.remove(&op) else {
            unreachable!(
                "op {} was answered twice, or never given to the core, though the core answers \
                 every op it is given exactly once (`Core`), and the runtime gives it each op \
                 once, under a number that only this takes away",
                op.0
            )
        };
        let (id, unanswered) = match asked {
            Asked::Agent(id, unanswered) => (id, unanswered),
            Asked::Body(job, waiting) => return self.watch(core, job, waiting, reply),
            Asked::Job(job) => {
                // A call whose thread has ended has no op left to answer.
                let _ = self
                    .call(job)
                    .orders
                    .send(Message::Order(relay::Order::Sandbox(reply)));
                return Ok(());
            }
        };
        let incoming = match unanswered {
            Unanswered::Query(incoming) => incoming,
            Unanswered::Call {
                incoming,
                payload,
                reference,
            } => {
                // Stored before the reply goes, since a call reads it, in the work phase or the
                // final one; a refused op's bytes are never written.
                if accepts(&reply) {
                    self.payloads.store(&payload, &reference)?;
                }
                incoming
            }
        };
        let what = format!("op {}'s reply", op.0);
        self.answer(id, &what, core.agent_due(id), |agent, by| {
            agent.reply(incoming, reply, by)
        })
    }

    fn answer(
        &mut self,
        id: AgentId,
        what: &str,
        by: Duration,
        write: impl FnOnce(&mut Agent<H::Clock>, Duration) -> io::Result<()>,
    ) -> Result<(), String> {
        let sent = match self.agents.get_mut(&id) {
            // A write past `by` would end the session, which the agent's teardown still needs, for
            // a delay of the host's own, such as hashing or storing the payload. The op stays in
            // flight, which wedges the agent's ops, but only until the core's next act: while the
            // agent works, `by` is the end of the work phase (`Core::tick_due`), so that act tears
            // the agent down; after `Abandon`, the run's end drops it.
            Some(_) if self.clock.now() >= by => Err(format!(
                "{what} wasn't sent: it was due by the core's next act, which has come"
            )),
            Some(agent) => write(agent, by).context(format_args!("{what} failed")),
            None => Err(format!("{what} wasn't sent: the agent's sandbox is gone")),
        };
        match sent {
            Ok(()) => Ok(()),
            Err(note) => self.log.entry(Entry::Note(note)),
        }
    }

    fn stop_job(&mut self, job: JobId) {
        // A call whose thread has ended has nothing left to stop.
        let _ = self.call(job).orders.send(Message::Stop);
    }

    fn owner(&self, caller: Caller) -> Option<AgentId> {
        match caller {
            Caller::Agent(agent) => Some(agent),
            Caller::Job(job) => self.jobs.get(&job).and_then(|call| call.owner),
        }
    }

    fn answer_body(&mut self, job: JobId, result: Result<LeaseStatusReply, String>) {
        let _ = self
            .call(job)
            .orders
            .send(Message::Order(relay::Order::Body(result)));
    }

    fn call(&mut self, job: JobId) -> &mut Called {
        // A type tying the job to its start would carry the runtime's sender through the core,
        // which holds no runtime state.
        let Some(call) = self.jobs.get_mut(&job) else {
            unreachable!(
                "job {} was stopped, answered or leased for, but never started, though the core \
                 acts only on a job it has started, and the `StartFinalCall` or `StartCall` that started it, \
                 performed before, kept a sender into its call's inbox, even if the call then \
                 failed as it started",
                job.0
            )
        };
        call
    }

    fn holder_trees(&mut self, lease: LeaseId, holder: Caller) -> Trees {
        let trees = match holder {
            // The core takes the agent's ops only while the agent works, its sandbox started.
            Caller::Agent(id) => self.agents.get(&id).map(Agent::trees),
            // The op came with them.
            Caller::Job(job) => self.call(job).trees.take(),
        };
        let Some(trees) = trees else {
            unreachable!(
                "lease {} was ordered a transfer with no trees of its holder's, though the core \
                 orders one only for an op of the holder's, taken while its sandbox runs, and a \
                 call relays each op with its sandbox's trees",
                lease.0
            )
        };
        trees
    }

    fn send_lease(&self, lease: LeaseId, message: Message<lease::Order>) {
        // A type tying the order to the open would carry the runtime's sender through the core,
        // which holds no runtime state.
        let Some(orders) = self.leases.get(&lease) else {
            unreachable!(
                "lease {} was given an order, but never opened, though the core orders only a \
                 lease it has opened, and the `StartLease` that opened it, performed before, kept \
                 a sender into its inbox, even if the lease then failed as it started",
                lease.0
            )
        };
        // A lease whose thread has ended has run its last command, and the core hears of its end.
        let _ = orders.send(message);
    }

    fn take_agents(&mut self) -> BTreeMap<AgentId, Agent<H::Clock>> {
        let mut agents = mem::take(&mut self.agents);
        // An agent may have started before the loop took its session from the inbox.
        self.held.extend(iter::from_fn(|| self.inbox.take()));
        for input in mem::take(&mut self.held) {
            match input {
                Input::Prepared(id, Ok(agent)) => {
                    agents.insert(id, *agent);
                }
                other => self.held.push_back(other),
            }
        }
        agents
    }

    fn stop_children(&mut self) {
        // Their sandboxes, left to the sweep, end with their sessions, so none runs on while
        // another's delete takes long. And each session's reader has then handed over all it will.
        drop(self.take_agents());
        let at = self.clock.now();
        for resident in self.residents.values_mut() {
            resident.close(at);
        }
        for call in self.jobs.values() {
            let _ = call.orders.send(Message::Stop);
        }
        for stop in self.leases.values() {
            let _ = stop.send(Message::Stop);
        }
    }

    fn sweep(&mut self) -> Result<(), String> {
        let sandboxes = self.sandboxes;
        thread::scope(|scope| {
            let sweep = scope.spawn(|| sandboxes.sweep());
            let mut settled = Ok(());
            while !sweep.is_finished() {
                settled = failed_also(settled, self.settle());
                thread::sleep(Duration::from_millis(1));
            }
            let swept = sweep.join();
            let swept = swept.unwrap_or_else(|panic| panic::resume_unwind(panic));
            failed_also(failed_also(swept, settled), self.settle())
        })
    }

    fn settle(&mut self) -> Result<(), String> {
        let mut failures = Vec::new();
        while let Some(input) = self.held.pop_front().or_else(|| self.inbox.take()) {
            let logged = match input {
                Input::Logged(_) if self.log.incomplete() => continue,
                Input::Logged(entry) => self.log.entry(entry),
                Input::Child(Report::Undeleted(reason)) => Err(reason),
                Input::Agent(..)
                | Input::Prepared(..)
                | Input::Launched(..)
                | Input::Shared(..)
                | Input::Child(
                    Report::Event(..)
                    | Report::CallEnded { .. }
                    | Report::Op { .. }
                    | Report::Model { .. },
                ) => Ok(()),
            };
            failures.extend(logged.err());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}
