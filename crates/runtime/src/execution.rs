//! One owner drives the sessions of every sandbox in the workflow.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::ops::ControlFlow;
use std::time::Duration;

use collect::Collector;
use decision::{CallResult, Caller, Core, Event, JobId, Outcome, PayloadRef};
use journal::Journal;
use placement::Placed;
use schema::ir::{AbsolutePath, Container, Mode};
use schema::sandbox::tree::Limits;
use schema::sandbox::{ExitStatus, Launch, RelativePath, Root};
use schema::workflow::{AgentId, TargetId, Workflow};
use session::Session;
pub use sim::{
    AgentWork, ListenerOperation, ModelOperation, Observation, ReapCrash, Report as Simulation,
    Schedule, SessionCommand, SimulationCall, SimulationEvent, SimulationFault, SimulationHost,
    SimulationRecovery, SimulationRun, SimulationScript, SimulationSubmission, SimulationTurn,
    TreeOperation, simulate, simulate_hosts, simulate_runs, simulate_schedule,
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
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) use commands::fill;
mod journal;
mod leases;
mod ledger;
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
mod listener;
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
mod trees;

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

struct Load {
    job: JobId,
    payload: PayloadRef,
}

struct Loaded {
    job: JobId,
    result: Result<Bytes, String>,
}

// One outstanding read per body. Only the active read needs a payload buffer.
#[derive(Default)]
struct Reads {
    active: Option<JobId>,
    waiting: VecDeque<Load>,
}

impl Reads {
    fn submit(&mut self, io: &mut dyn Io, load: Load) -> Result<(), String> {
        if self.active.is_some() {
            self.waiting.push_back(load);
            return Ok(());
        }
        self.active = Some(load.job);
        io.submit(Work::Load(load))
    }

    fn cancel(&mut self, io: &mut dyn Io, job: JobId) {
        if self.active == Some(job) {
            // Keep the reader occupied until its last operation completes.
            io.cancel_load();
        } else {
            self.waiting.retain(|load| load.job != job);
        }
    }

    fn complete(&mut self, io: &mut dyn Io, job: JobId) -> Result<(), String> {
        assert_eq!(self.active.take(), Some(job));
        if let Some(load) = self.waiting.pop_front() {
            self.submit(io, load)?;
        }
        Ok(())
    }
}

enum Work {
    Load(Load),
    Append(crate::log::Append),
    Publish(crate::record::replace::Publication),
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
    Captured(Result<crate::model::Completion, String>),
    Tree(trees::Completion),
    Upstream(u64, io::Result<()>),
    Loaded(Loaded),
    Appended(Result<(), crate::log::Failure>),
    Published(Result<(), String>),
    Socket(u64),
    ReleaseFailedStart(u64, String),
    AdmissionFailed(u64, String),
    StartFailed(u64, crate::sandbox::StartFailure),
    Connected(u64),
    Deleted(u64, Result<(), String>),
    WorkFinished(Result<(), String>),
}

trait Io {
    fn tree(&mut self, request: trees::Request) -> Result<Option<trees::Completion>, String>;
    fn cancel_load(&mut self);
    fn capture(
        &mut self,
        request: crate::model::Request,
    ) -> Result<Option<crate::model::Completion>, String>;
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
    fn interest(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()>;
    fn hold_connection(&mut self, id: u64) -> io::Result<()>;
    fn close(&mut self, id: u64) -> io::Result<()>;
}

trait Shutdown: Io {
    fn finish_capture(&mut self) -> Result<Option<crate::model::Completion>, String>;
    fn begin_drain(&mut self);
    fn drain_providers(
        &mut self,
        wait: cleanup::WaitFor,
        settled: Result<(), String>,
    ) -> ControlFlow<Result<(), String>, Result<(), String>>;
    fn start_sweep(&mut self) -> Result<(), String>;
    fn finish_sweep(&mut self, cleanup: Result<(), String>) -> Result<(), String> {
        cleanup
    }
    fn stop_work(&mut self, keep: &std::collections::BTreeSet<u64>) -> io::Result<()>;
    fn wait_for_cleanup(
        &mut self,
        timeout: Duration,
        completions: &mut Vec<Ready>,
    ) -> Result<Vec<Ready>, String>;
}

struct Owner<'w> {
    placed: &'w Placed,
    bodies: &'w Bodies<'w>,
    routing: routing::Routing<'w>,
    core: Core<'w>,
    tick_due: Duration,
    trees: trees::Queue,
    next_id: u64,
    slots: BTreeMap<u64, Slot<'w>>,
    callers: BTreeMap<Caller, Binding<'w>>,
    shared: BTreeMap<TargetId, u64>,
    leases: BTreeMap<decision::LeaseId, leases::Lease>,
    transfers: transfer::Transfers,
    waiting: usize,
    waiters: BTreeMap<decision::LeaseId, crate::scoped::Waiter>,
    results: Results,
    next_op: u64,
    events: VecDeque<(Duration, Incoming)>,
    entries: Vec<Entry>,
    refusals: Vec<(Caller, gateway::RefusedOp)>,
    reads: Reads,
    compute: VecDeque<JobId>,
    blocked: VecDeque<(JobId, Command)>,
    verdict: Verdict<'w>,
}

enum Verdict<'w> {
    Work,
    Verifying(Box<Call<'w>>),
    Judging(JobId),
    Publishing(JobId, Outcome),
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

struct Slot<'w> {
    owner: Option<AgentId>,
    which: Which,
    container: Container,
    by: Duration,
    session: Session,
    watch: Option<Interest>,
    collector: Collector,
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

impl<'w> Owner<'w> {
    fn new(
        placed: &'w Placed,
        bodies: &'w Bodies<'w>,
        core: Core<'w>,
        routing: routing::Routing<'w>,
    ) -> Self {
        Self {
            placed,
            bodies,
            tick_due: core.tick_due(),
            core,
            trees: trees::Queue::new(placed.workflow()),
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
            reads: Reads::default(),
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

fn command_dir(command: u64) -> RelativePath {
    schema::sandbox::log_dir().join(&RelativePath::from(command))
}
