//! One owner drives the sessions of every sandbox in the workflow.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::Duration;

use collect::{Collector, Destination};
use decision::{CallResult, Caller, Core, Event, JobId, Outcome, PayloadRef};
use journal::Journal;
use placement::Placed;
use schema::ir::{AbsolutePath, Container, Mode};
use schema::sandbox::tree::Limits;
use schema::sandbox::{ExitStatus, Launch, RelativePath, Root};
use schema::workflow::{AgentId, TargetId, Workflow};
use session::Session;
pub use sim::{
    Observation, OutputCall, ReapCrash, Report as Simulation, Schedule, SimulationFault,
    SimulationScript,
};
use stdx::Context as _;
use stdx::reactor::Interest;
use target::Target;

use crate::log::Targeted;
use crate::op::{Asked, request};
use crate::sandbox::Which;
use crate::task::Bodies;
use crate::turn::Results;
use crate::{Entry, Stopped};

pub(crate) mod cleanup;
mod collect;
mod commands;
mod journal;
mod leases;
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
#[cfg(all(target_os = "linux", feature = "live"))]
mod live;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(super) use live::run;
mod owner;
mod provision;
mod routing;
mod session;
mod shared;
mod sim;
mod slots;
mod target;
mod transfer;

type Bytes = Box<[u8]>;

enum Part {
    Dir(RelativePath, Mode),
    File(RelativePath, Mode, Bytes),
}

enum Command {
    Put {
        dir: AbsolutePath,
        root: Root,
        parts: Vec<Part>,
    },
    Start(Launch),
    Kill,
    Freeze,
    Collect(Collection),
}

struct Collection {
    path: AbsolutePath,
    into: RelativePath,
    limits: Limits,
    read: Option<RelativePath>,
}

enum Reply {
    Loaded(Result<Bytes, String>),
    Session(Result<schema::sandbox::op::LeaseStatusReply, String>),
    Done,
    Exited(ExitStatus),
    Collected(Option<Vec<u8>>),
    Failed(String),
}

enum Step {
    Session(decision::Request, crate::scoped::Operation),
    Load(PayloadRef),
    Compute,
    Send(Command),
    Wait,
    Finish(Result<CallResult, String>),
}

enum Incoming {
    Decision(Event),
    Op(decision::Request, Asked),
    Log(Entry),
    Model {
        id: u64,
        number: u32,
        request: gateway::ModelRequest,
    },
}

enum Work {
    Load {
        job: JobId,
        payload: PayloadRef,
    },
    Append {
        line: Vec<u8>,
        durable: bool,
    },
    Create {
        id: u64,
        which: Which,
        ops: bool,
        expires: Duration,
        by: Duration,
    },
    Delete {
        id: u64,
    },
    Verify {
        id: u64,
    },
}

struct Endpoint {
    host: String,
    port: u16,
    secure: bool,
}

enum Ready {
    Upstream(u64, io::Result<()>),
    Loaded(JobId, Result<Bytes, String>),
    Appended(Result<(), crate::log::Failure>),
    Socket(u64),
    ReleaseFailedStart(u64, String),
    AdmissionFailed(u64, String),
    StartFailed(u64, crate::sandbox::StartFailure),
    Connected(u64),
    Deleted(u64, Result<(), String>),
    WorkFinished(Result<(), String>),
}

trait Io {
    fn exchange(&self, number: u64) -> Box<dyn crate::model::Captured>;
    fn cancel_load(&mut self, job: JobId);
    fn upstream_open(&mut self, id: u64, endpoint: &Endpoint, by: Duration) -> io::Result<()>;
    fn upstream_read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn upstream_write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize>;
    fn upstream_watch(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()>;
    fn upstream_close(&mut self, id: u64) -> io::Result<()>;
    fn now(&self) -> Duration;
    fn entries(&mut self) -> &mut Vec<Entry>;
    fn submit(&mut self, work: Work) -> Result<(), String>;
    fn wait(&mut self, timeout: Duration, ready: &mut Vec<Ready>) -> Result<(), Stopped>;
    fn read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize>;
    fn interest(&mut self, id: u64, interest: Interest) -> io::Result<()>;
    fn close(&mut self, id: u64) -> io::Result<()>;
}

trait Shutdown: Io {
    fn begin_drain(&mut self);
    fn stop_work(&mut self, keep: &std::collections::BTreeSet<u64>) -> io::Result<()>;
    fn wait_for_cleanup(
        &mut self,
        timeout: Duration,
        completions: &mut Vec<Ready>,
    ) -> Result<Vec<u64>, String>;
}

struct Owner<'w, D: Destination> {
    placed: &'w Placed,
    bodies: &'w Bodies<'w>,
    routing: routing::Routing<'w>,
    hard_end: Duration,
    teardown: Duration,
    core: Core<'w>,
    tick_due: Duration,
    destinations: D,
    next_id: u64,
    slots: BTreeMap<u64, Slot<'w, D>>,
    callers: BTreeMap<Caller, Binding<'w>>,
    shared: BTreeMap<TargetId, u64>,
    leases: BTreeMap<decision::LeaseId, leases::Lease>,
    transfers: transfer::Transfers<D::Tree>,
    waiting: usize,
    waiters: BTreeMap<decision::LeaseId, crate::scoped::Waiter>,
    results: Results,
    next_op: u64,
    events: VecDeque<(Duration, Incoming)>,
    entries: Vec<Entry>,
    refusals: Vec<(Caller, gateway::RefusedOp)>,
    compute: VecDeque<JobId>,
    blocked: VecDeque<(JobId, Command)>,
    verdict: Verdict<'w>,
}

enum Verdict<'w> {
    Work,
    Verifying(Box<Call<'w>>),
    Judging(JobId),
    Published(Outcome),
}

impl Verdict<'_> {
    fn published(&self) -> bool {
        matches!(self, Self::Published(_))
    }
}

// Deriving a second owner for a live ID would also discard its cleanup state.
fn register<K: Ord + std::fmt::Debug, V>(owners: &mut BTreeMap<K, V>, id: K, value: V) {
    match owners.entry(id) {
        std::collections::btree_map::Entry::Vacant(slot) => {
            slot.insert(value);
        }
        std::collections::btree_map::Entry::Occupied(slot) => {
            unreachable!("duplicate owner for {:?}", slot.key())
        }
    }
}

// The binding survives until teardown. A fresh target also holds its
// call here until the prepared slot takes over execution.
struct Binding<'w> {
    id: u64,
    pending: Option<Box<Call<'w>>>,
}

struct Slot<'w, D: Destination> {
    owner: Option<AgentId>,
    which: Which,
    container: Container,
    by: Duration,
    session: Session,
    writes: bool,
    collector: Collector<D>,
    stage: Stage<'w>,
}

enum Stage<'w> {
    Cancelled,
    Creating,
    Hello,
    Refusing(String),
    Preparing(VecDeque<Command>),
    Prepared,
    Launching {
        observed: bool,
        retiring: bool,
    },
    Agent,
    Idle(crate::body::Stdin),
    Running(Box<Call<'w>>),
    Releasing(Box<shared::Release>),
    Lease(leases::Runner),
    Closing {
        freezing: bool,
        remaining: VecDeque<Collection>,
        result: Option<Result<CallResult, String>>,
    },
    AwaitingPublication,
    Deleting,
}

struct Call<'w> {
    job: JobId,
    which: Which,
    owner: Option<AgentId>,
    timeout: Duration,
    target: Target<'w>,
}

impl<'w, D: Destination> Owner<'w, D> {
    fn new(
        placed: &'w Placed,
        bodies: &'w Bodies<'w>,
        core: Core<'w>,
        destinations: D,
        routing: routing::Routing<'w>,
    ) -> Self {
        let hard_end = decision::lasts(placed);
        let last = placed.workflow().final_call();
        let teardown = hard_end
            .saturating_sub(last.timeout)
            .saturating_sub(placed.startup(last.target.role()));
        Self {
            placed,
            bodies,
            hard_end,
            teardown,
            tick_due: core.tick_due(),
            core,
            destinations,
            routing,
            next_id: 0,
            slots: BTreeMap::new(),
            callers: BTreeMap::new(),
            shared: BTreeMap::new(),
            leases: BTreeMap::new(),
            transfers: transfer::Transfers::default(),
            waiting: 0,
            waiters: BTreeMap::new(),
            results: Results::default(),
            next_op: 0,
            events: VecDeque::new(),
            entries: Vec::new(),
            refusals: Vec::new(),
            compute: VecDeque::new(),
            blocked: VecDeque::new(),
            verdict: Verdict::Work,
        }
    }

    fn outcome(self) -> Option<Outcome> {
        match self.verdict {
            Verdict::Published(outcome) => Some(outcome),
            _ => None,
        }
    }

    fn bind(&mut self, caller: Caller, id: u64, pending: Option<Box<Call<'w>>>) {
        register(&mut self.callers, caller, Binding { id, pending });
    }

    fn caller(&self, caller: Caller) -> Option<u64> {
        self.callers.get(&caller).map(|binding| binding.id)
    }

    fn workflow(&self) -> &'w Workflow {
        self.placed.workflow()
    }
}

/// Supply a nonempty sequence of output calls per agent, in declaration
/// order, and a fresh provider whose virtual clock starts at zero.
///
/// Targets can exchange files and run `cat` on staged input without starting
/// a process. The report retains the trace and stored bytes on a stopped run.
pub fn simulate(
    placed: &Placed,
    bodies: &Bodies<'_>,
    provider: &impl provider::Simulated,
    schedule: Schedule,
    outputs: Vec<Vec<OutputCall>>,
    script: SimulationScript<'_>,
) -> Result<Simulation, Stopped> {
    let workflow = placed.workflow();
    let run = provider::RunTag::try_from("simulation".to_owned())?;
    let reserved = crate::sandbox::reserve(placed, |_, phases| provider.reserve(&run, phases))?;
    let mut world = sim::World::new(
        schedule.seed,
        outputs,
        placed,
        provider,
        run,
        schedule.fault,
    )?;
    let budgets;
    let tables;
    let routing = if let Some(routes) = world.script(script)? {
        let served = crate::model::routes(workflow, routes.servings)?;
        tables = routing::tables(workflow, &served);
        budgets = routes.budgets;
        routing::Routing::new(&tables, budgets.unspent())
    } else {
        if workflow
            .roles()
            .any(|(role, _)| workflow.model(role).is_some())
        {
            return Err("supply the simulated model routes".to_owned().into());
        }
        tables = BTreeMap::new();
        routing::Routing::new(&tables, BTreeMap::new())
    };
    let (core, actions) = Core::start(placed);
    let assets = match world.publish() {
        Ok(assets) => assets,
        Err(reason) => return world.report(None, Err(reason), None),
    };
    let mut record = world.start(&actions, assets)?;
    let mut owner = Owner::new(placed, bodies, core, record.files.clone(), routing);
    let completed = owner.drive(&mut world, &mut record, actions);
    let completed = world.shutdown(&mut owner, completed);
    let (outcome, result) = if world.restarted() {
        let outcome = owner.outcome();
        drop(reserved);
        let released = world.recover(schedule.reap);
        let result = if outcome.is_some() {
            released.map_err(Stopped::Failed)
        } else {
            crate::failed_also(completed, released)
        };
        (outcome, result)
    } else {
        let result = crate::failed_also(completed, world.settle(&mut record, &mut owner));
        (owner.outcome(), result)
    };
    if let Some(outcome) = outcome {
        world.report(Some(record), Ok(outcome), result.err())
    } else {
        let why = result
            .err()
            .unwrap_or_else(|| Stopped::Failed("the run ended without a verdict".into()));
        world.report(Some(record), Err(why), None)
    }
}

fn command_dir(command: u64) -> RelativePath {
    schema::sandbox::log_dir().join(&RelativePath::from(command))
}
