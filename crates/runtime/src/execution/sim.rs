//! A deterministic provider and sandbox sockets driven by the production owner.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use decision::{Action, Event, Outcome, PayloadRef};
use files::Files;
use gateway::ModelRequest;
use placement::{ByProvider, Placed};
use provider::{RunTag, Simulated, UnixTime};
use sandbox::Sandbox;
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::op::{OpCall, OpReply, Receipt};
use schema::workflow::AgentId;
use stdx::reactor::Interest;

use super::provision::{Live, Provision};
use super::{Bytes, Endpoint, Entry, Io, Journal, Owner, Ready, Shutdown, Stopped, Which, Work};
use crate::log::{Encoder, Sink as _, Storage};
use crate::record::claim::Claim;
use crate::record::{self, Stored};

mod assets;
mod capture;
mod cloud;
mod disk;
mod files;
mod listener;
mod requests;
mod runs;
mod sandbox;
mod schedule;
mod service;
mod tree;
mod upstream;

use requests::Pending;
pub use runs::{
    SimulationEvent, SimulationHost, SimulationRecovery, SimulationRun, SimulationSubmission,
    SimulationTurn, simulate, simulate_hosts, simulate_runs, simulate_schedule,
};
pub use schedule::{
    AgentWork, ListenerOperation, ModelOperation, ReapCrash, Schedule, SessionCommand,
    SimulationCall, SimulationFault, SimulationScript, TreeOperation,
};

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub outcome: Result<Outcome, Stopped>,
    pub cleanup_error: Option<Stopped>,
    pub trace: Vec<(Duration, Observation)>,
    /// Length of the synced prefix of `log.jsonl`.
    pub durable: usize,
    pub files: BTreeMap<PathBuf, Vec<u8>>,
    /// After a driver crash, the outcome, receipts and ownership files as they
    /// survived before the first reap. All other files are unchanged in `files`.
    pub before_reap: Option<BTreeMap<PathBuf, Vec<u8>>>,
    pub sandboxes: BTreeMap<u64, BTreeMap<PathBuf, Vec<u8>>>,
    pub live: BTreeSet<u64>,
    pub deleted: Vec<u64>,
    pub replies: Vec<OpReply>,
    pub payloads: BTreeMap<Sha256Digest, Bytes>,
    pub events: Vec<(Duration, Event, Vec<Action>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Observation {
    Injected(SimulationFault),
    ReapCrash(ReapCrash),
    Reaped,
    JobRead(u64),
    LocalRefusal {
        slot: u64,
        message: String,
    },
    WaitFailed {
        job: Option<u64>,
        message: String,
    },
    JobEnded(u64),
    JobWait {
        job: u64,
        pending: bool,
    },
    Recovered {
        claims: usize,
        published: bool,
    },
    Truncated {
        before: usize,
        after: usize,
    },
    Create {
        id: u64,
        sandbox: Name,
        ops: bool,
        by: Duration,
    },
    Dispatch(Name),
    Checkpoint(u64),
    CancelCreate(u64),
    Load {
        id: u64,
        payload: PayloadRef,
    },
    Loaded(u64),
    Stored(PayloadRef),
    Tree(TreeOperation),
    ModelRecord {
        number: u64,
        operation: ModelOperation,
    },
    /// Largest total of queued model body bytes, including the pending write.
    ModelBuffered(u64),
    Listener(u64, ListenerOperation),
    Inspect(u64),
    Console(u64),
    Accept(u64),
    SandboxTurn(u64),
    FinalAck {
        slot: u64,
        remaining: u64,
    },
    OutputSent {
        slot: u64,
        index: usize,
    },
    OutputRead {
        slot: u64,
        index: usize,
        receipt: Option<Receipt>,
    },
    InspectorRead(u64),
    ModelRead {
        request: u32,
        complete: bool,
        bytes: u64,
    },
    Read(u64, Vec<u8>),
    Write(u64, Vec<u8>),
    Blocked(u64, Interest),
    UpstreamOpen {
        id: u64,
        host: String,
        port: u16,
        secure: bool,
    },
    UpstreamRead(u64, usize),
    UpstreamClose(u64),
    Append {
        line: Vec<u8>,
        durable: bool,
    },
    Appended,
    SyncFailed {
        durable: usize,
    },
    Synced,
    Publishing,
    VerdictLinked,
    Published,
    Close(u64),
    Delete(u64),
    Deleted(u64),
    /// The sandbox's deletion was confirmed and its receipt was synced.
    ReleaseRecorded(u64),
    /// A sweep confirmed release without a local allocation record.
    Reclaimed {
        provider: Name,
        id: String,
    },
    FinishWork,
}

struct Script {
    outputs: Vec<SimulationCall>,
    plan: Plan,
}

enum Plan {
    Direct(Duration),
    Race,
    Ops(VecDeque<(Duration, OpCall)>),
    Work { requests: AgentWork, wait: Duration },
    Model(Model),
}

struct Model {
    request: ModelRequest,
    upstream_path: String,
    upstream_body_sha256: [u8; 32],
    attempts: u32,
}

struct World<'w> {
    installation: &'w runs::Installation<'w>,
    origin: Duration,
    delay: Duration,
    sockets: PathBuf,
    listener: Option<(Duration, super::listener::Completion<()>)>,
    placed: &'w Placed,
    providers: ByProvider<&'w dyn Simulated>,
    seed: u64,
    hard_end: Duration,
    cloud: cloud::Cloud<'w>,
    cleanup: Option<Box<super::cleanup::Cleanup>>,
    writes: VecDeque<(Duration, super::ledger::Request)>,
    provider_io: Option<service::Deferred<'w>>,
    reap: Option<ReapCrash>,
    before_reap: Option<BTreeMap<PathBuf, Vec<u8>>>,
    provision: Provision<'w, cloud::Check<'w>>,
    run: RunTag,
    live: BTreeMap<u64, Live>,
    arrivals: BTreeMap<u64, (Duration, cloud::Check<'w>)>,
    fragments: u64,
    socket_bytes: u64,
    schedule: u64,
    disk: disk::Disk,
    storage: Rc<Memory>,
    scripts: BTreeMap<AgentId, Script>,
    models: crate::model::Service<capture::Memory>,
    capture: Option<capture::Pending>,
    responses: VecDeque<Vec<(Duration, Vec<u8>)>>,
    upstreams: BTreeMap<u64, upstream::Socket>,
    images: Option<schema::workflow::ByRole<provider::ImageRef>>,
    assets: crate::sandbox::assets::Held,
    pending: VecDeque<Pending>,
    trees: super::trees::Service<Files>,
    tree_request: Option<tree::Pending>,
    logged: Vec<Entry>,
    peers: BTreeMap<u64, Sandbox>,
    // Only the observer maps provider receipts back to pre-crash slot numbers.
    resources: BTreeMap<&'w Name, BTreeMap<String, u64>>,
    snapshots: BTreeMap<u64, BTreeMap<PathBuf, Vec<u8>>>,
    deleted: Vec<u64>,
    replies: Vec<OpReply>,
}

impl<'w> World<'w> {
    fn new(
        schedule: Schedule,
        origin: Duration,
        outputs: Vec<Vec<SimulationCall>>,
        placed: &'w Placed,
        installation: &'w runs::Installation<'w>,
        run: RunTag,
        sockets: PathBuf,
    ) -> Result<Self, String> {
        let seed = schedule.seed;
        let workflow = placed.workflow();
        if outputs.len() != workflow.agents().len() {
            return Err("supply one sequence of output calls per agent".into());
        }
        let providers = installation.select(placed)?;
        let storage = Rc::new(Memory {
            clock: installation.clock.since(origin),
            fault: Cell::new(schedule.fault),
            dispatched: Cell::default(),
            crashed: Cell::default(),
            interrupted: Cell::default(),
            trace: RefCell::default(),
            bytes: RefCell::default(),
            durable: Cell::default(),
            payloads: RefCell::default(),
        });
        let mut scripts = BTreeMap::new();
        for (agent, outputs) in workflow.agents().zip(outputs) {
            scripts.insert(
                agent.id,
                Script {
                    outputs,
                    plan: Plan::Direct(Duration::ZERO),
                },
            );
        }
        Ok(Self {
            installation,
            placed,
            providers,
            seed,
            origin,
            socket_bytes: 0,
            delay: Duration::ZERO,
            sockets,
            listener: None,
            hard_end: decision::lasts(placed),
            cloud: cloud::Cloud::default(),
            cleanup: None,
            writes: VecDeque::new(),
            provider_io: None,
            reap: None,
            before_reap: None,
            provision: Provision::new(BTreeMap::new()),
            disk: disk::Disk::new(&run),
            run,
            live: BTreeMap::new(),
            arrivals: BTreeMap::new(),
            fragments: seed,
            schedule: seed ^ 0x437b_9859_6575_7ef9,
            scripts,
            models: crate::model::Service::new(capture::Memory::default()),
            capture: None,
            responses: VecDeque::new(),
            upstreams: BTreeMap::new(),
            storage,
            images: None,
            assets: BTreeMap::new(),
            pending: VecDeque::new(),
            trees: super::trees::Service::new(Files::default()),
            tree_request: None,
            logged: Vec::new(),
            peers: BTreeMap::new(),
            resources: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            deleted: Vec::new(),
            replies: Vec::new(),
        })
    }

    fn script<'a>(
        &mut self,
        script: SimulationScript<'a>,
    ) -> Result<Option<crate::ModelRoutes<'a>>, String> {
        let agent = self
            .scripts
            .values_mut()
            .next()
            .ok_or("a simulation needs an agent")?;
        match script {
            SimulationScript::Direct => {}
            SimulationScript::Paced(delay) => agent.plan = Plan::Direct(delay),
            SimulationScript::Ops(agents) => self.plans(agents, |ops| Plan::Ops(ops.into()))?,
            SimulationScript::Work { agents, wait } => {
                self.plans(agents, |requests| Plan::Work { requests, wait })?;
            }
            SimulationScript::Race => {
                if agent.outputs.len() != 2 {
                    return Err("a race needs two output calls".into());
                }
                agent.plan = Plan::Race;
            }
            SimulationScript::Model {
                routes,
                request,
                upstream_path,
                upstream_body_sha256,
                responses,
            } => {
                if agent.outputs.len() < 2 {
                    return Err("a model script needs calls before and after the response".into());
                }
                let attempts =
                    u32::try_from(responses.len()).map_err(|_| "too many scripted replies")?;
                for parts in &responses {
                    if !parts.is_sorted_by_key(|part| part.0)
                        || parts.iter().any(|part| part.1.is_empty())
                    {
                        return Err("supply nonempty model fragments in time order".to_owned());
                    }
                }
                agent.plan = Plan::Model(Model {
                    request,
                    upstream_path,
                    upstream_body_sha256,
                    attempts,
                });
                self.responses = responses.into();
                return Ok(Some(routes));
            }
        }
        Ok(None)
    }

    fn plans<T>(
        &mut self,
        mut agents: BTreeMap<Name, T>,
        plan: impl Fn(T) -> Plan,
    ) -> Result<(), String> {
        let workflow = self.placed.workflow();
        for (id, script) in &mut self.scripts {
            if let Some(requests) = agents.remove(&workflow.sandbox(id.role()).name) {
                script.plan = plan(requests);
            }
        }
        if let Some(name) = agents.keys().next() {
            return Err(format!("no agent named `{name}`"));
        }
        Ok(())
    }

    fn start(
        &mut self,
        actions: &[Action],
        assets: Vec<crate::log::AssetPublished>,
    ) -> Result<Record, String> {
        let mut log = Encoder::new("log.jsonl".into(), Rc::clone(&self.storage), assets);
        // Production writes and syncs run_started before handing off to the owner.
        let epoch = UnixTime::after_epoch(self.origin);
        log.start(self.placed.workflow(), epoch, self.hard_end, actions)?;
        let bytes = self.storage.bytes.borrow();
        let (synced, pending) = bytes.split_at(self.storage.durable.get());
        for (line, durable) in [(synced, true), (pending, false)] {
            if !line.is_empty() {
                self.storage.observe(Observation::Append {
                    line: line.to_vec(),
                    durable,
                });
                self.storage.observe(Observation::Appended);
            }
        }
        Ok(Record {
            log,
            events: Vec::new(),
        })
    }

    fn restarted(&self) -> bool {
        self.storage.crashed.get()
    }

    // A signal, failed directory sync or lost reply can leave a linked
    // verdict the owner never acknowledged. Disk::complete checks its bytes.
    fn observed(&self, owner: Owner<'_>) -> Option<Outcome> {
        let bytes = owner.routing.peak_model_bytes();
        if bytes != 0 {
            self.storage.observe(Observation::ModelBuffered(bytes));
        }
        if let super::Verdict::Publishing(_, outcome) = owner.verdict {
            self.disk.verdict().map(|_| outcome)
        } else {
            owner.outcome()
        }
    }

    fn settle(&mut self, record: &mut Record, owner: &mut Owner<'_>) -> Result<(), String> {
        let late = self.finish_append();
        self.finish_trees();
        owner.settle(&mut record.log, late, &mut self.logged)
    }

    fn report(
        mut self,
        record: Option<Record>,
        outcome: Result<Outcome, Stopped>,
        cleanup_error: Option<Stopped>,
    ) -> Result<Report, Stopped> {
        let crashed = self.restarted();
        let (mut files, events) = if let Some(mut record) = record {
            if !crashed {
                self.flush(
                    &mut record,
                    outcome.as_ref().err().or(cleanup_error.as_ref()),
                )?;
            }
            let mut files = self.trees.files().contents();
            files.append(&mut self.models.storage.files);
            files.insert("log.jsonl".into(), self.storage.bytes.take());
            (files, record.events)
        } else {
            (BTreeMap::new(), Vec::new())
        };
        let mut sandboxes = self.snapshots;
        sandboxes.extend(
            self.peers
                .into_iter()
                .map(|(id, peer)| (id, peer.contents())),
        );
        let storage = Rc::into_inner(self.storage)
            .ok_or_else(|| "a simulated client still owns the record".to_owned())?;
        self.disk.complete(
            self.placed.workflow(),
            outcome.as_ref(),
            cleanup_error.as_ref(),
            crashed,
        )?;
        files.extend(self.disk.into_files());
        Ok(Report {
            outcome,
            cleanup_error,
            trace: storage.trace.into_inner(),
            files,
            before_reap: self.before_reap,
            durable: storage.durable.get(),
            sandboxes,
            live: self
                .resources
                .into_values()
                .flat_map(BTreeMap::into_values)
                .collect(),
            deleted: self.deleted,
            replies: self.replies,
            payloads: storage.payloads.into_inner(),
            events,
        })
    }

    fn flush(&mut self, record: &mut Record, stopped: Option<&Stopped>) -> Result<(), String> {
        let before = self.storage.bytes.borrow().len();
        if !record.log.incomplete() {
            if let Some(error @ Stopped::Interrupted(_)) = stopped {
                record.log.note(&format!("the run {error}"))?;
            }
            for entry in self.logged.drain(..) {
                record.log.entry(entry)?;
            }
            if let Some(error @ Stopped::Failed(_)) = stopped {
                record.log.note(&format!("the run {error}"))?;
            }
        }
        let line = self.storage.bytes.borrow()[before..].to_vec();
        let appended = !line.is_empty();
        if appended {
            self.storage.observe(Observation::Append {
                line,
                durable: true,
            });
        }
        let durable = self.storage.durable.get();
        self.storage.sync().map_err(|why| why.to_string())?;
        if appended {
            self.storage.observe(Observation::Appended);
        } else if self.storage.durable.get() != durable {
            self.storage.observe(Observation::Synced);
        }
        Ok(())
    }

    // Consume a deterministic part of a frame, sometimes none even after a
    // readiness notification. Socket interest must stay armed across retries.
    fn fragment(&mut self, offered: usize) -> usize {
        self.fragments = stdx::lcg_next(self.fragments);
        let byte = self.fragments.to_be_bytes()[0];
        if byte < 32 {
            0
        } else {
            offered.min(1 + usize::from(byte % 63))
        }
    }

    fn peer(&mut self, id: u64) -> io::Result<&mut Sandbox> {
        self.peers
            .get_mut(&id)
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    fn upstream(&mut self, id: u64) -> io::Result<&mut upstream::Socket> {
        self.upstreams
            .get_mut(&id)
            .ok_or(io::ErrorKind::NotConnected.into())
    }

    fn ready(&self, timeout: &mut Duration, ready: &mut Vec<Ready>) {
        let now = self.now();
        let mut offer = |at: Option<Duration>, event| {
            if let Some(at) = at {
                if at <= now {
                    ready.push(event);
                } else {
                    *timeout = (*timeout).min(at.saturating_sub(now));
                }
            }
        };
        for (&id, peer) in &self.peers {
            offer(peer.wake(), Ready::Socket(id));
        }
        for (&id, peer) in &self.upstreams {
            offer(peer.wake(), Ready::Upstream(id, Ok(())));
        }
        if !ready.is_empty() {
            let [_, _, first, batch, ..] = self.schedule.to_be_bytes();
            let index = usize::from(first) % ready.len();
            ready.rotate_left(index);
            ready.truncate(1 + usize::from(batch) % ready.len());
        }
    }

    fn check_interrupt(&mut self, timeout: &mut Duration) -> Result<(), Stopped> {
        if let Some(fault @ SimulationFault::InterruptAfter(at)) = self.storage.fault.get()
            && self.now() > at
        {
            self.storage.interrupt(fault);
        }
        if let Some(fault @ SimulationFault::InterruptStalled(at)) = self.storage.fault.get() {
            if self.now() >= at {
                for peer in self.peers.values_mut() {
                    peer.stall();
                }
                self.storage.interrupt(fault);
            } else {
                *timeout = (*timeout).min(at.saturating_sub(self.now()));
            }
        }
        if self.storage.interrupted.get() {
            return Err(Stopped::Interrupted(crate::Signal::Term));
        }
        Ok(())
    }

    fn advance(&mut self, timeout: &mut Duration) -> Result<Vec<Ready>, String> {
        let mut ready = self.listeners(timeout)?;
        ready.extend(self.providers(timeout)?);
        Ok(ready)
    }

    fn tick(&mut self) -> Result<(), String> {
        // A compute-only turn must still move the clock towards pending deadlines.
        self.schedule = stdx::lcg_next(self.schedule);
        let delay = self.schedule.to_be_bytes()[0];
        let elapsed = Duration::from_nanos(500 + u64::from(delay) * 4);
        let at = self
            .installation
            .clock
            .now()
            .checked_add(elapsed)
            .ok_or("the driver's turn overflows the host clock")?;
        self.installation.advance_to(at)
    }
}

impl Io for World<'_> {
    fn tree(
        &mut self,
        request: super::trees::Request,
    ) -> Result<Option<super::trees::Completion>, String> {
        self.submit_tree(request)
    }

    fn cancel_load(&mut self) {
        let now = self.now();
        for pending in &mut self.pending {
            // A reply already waiting on the channel cannot be withdrawn.
            if let Pending::Load(at, load) = pending
                && *at > now
            {
                *pending = Pending::Failed(Ready::Loaded(super::Loaded {
                    job: load.job,
                    result: Err("the payload read was cancelled".into()),
                }));
            }
        }
    }

    fn capture(
        &mut self,
        request: crate::model::Request,
    ) -> Result<Option<crate::model::Completion>, String> {
        self.record_model(request)
    }

    fn upstream_open(&mut self, id: u64, endpoint: &Endpoint, by: Duration) -> io::Result<()> {
        if self.now() >= by {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let std::collections::btree_map::Entry::Vacant(slot) = self.upstreams.entry(id) else {
            return Err(io::ErrorKind::AlreadyExists.into());
        };
        let reply = self
            .responses
            .pop_front()
            .ok_or(io::ErrorKind::ConnectionRefused)?;
        if self.storage.inject(SimulationFault::ConnectTimeout) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        slot.insert(upstream::Socket::new(reply));
        self.storage.observe(Observation::UpstreamOpen {
            id,
            host: endpoint.host.clone(),
            port: endpoint.port,
            secure: endpoint.secure,
        });
        Ok(())
    }

    fn upstream_read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize> {
        let now = self.now();
        let limit = buf.len().min(1024 * self.fragment(16));
        let n = self.upstream(id)?.read(now, &mut buf[..limit])?;
        self.storage.observe(Observation::UpstreamRead(id, n));
        Ok(n)
    }

    fn upstream_write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        let now = self.now();
        let count = self.fragment(bytes.len());
        let Some(Plan::Model(model)) = self.scripts.values().next().map(|script| &script.plan)
        else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let written = self
            .upstreams
            .get_mut(&id)
            .ok_or(io::ErrorKind::NotConnected)?
            .write(now, &bytes[..count], model)?;
        self.socket_bytes += written as u64;
        Ok(written)
    }

    fn upstream_watch(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()> {
        self.upstream(id)?.interest = interest;
        Ok(())
    }

    fn upstream_close(&mut self, id: u64) -> io::Result<()> {
        if self.upstreams.remove(&id).is_some() {
            self.storage.observe(Observation::UpstreamClose(id));
        }
        Ok(())
    }

    fn now(&self) -> Duration {
        self.storage.now()
    }

    fn entries(&mut self) -> &mut Vec<Entry> {
        &mut self.logged
    }

    fn submit(&mut self, work: Work) -> Result<(), String> {
        let pending = match work {
            Work::Publish(publication) => {
                self.storage.observe(Observation::Publishing);
                self.enqueue(super::ledger::Request::Publish(publication));
                return Ok(());
            }
            Work::Load(load) => self.load(load)?,
            Work::Append(batch) => self.append(batch)?,
            Work::Verify { id } => {
                self.storage.observe(Observation::FinishWork);
                let Some(done) = self.verify(id)? else {
                    return Ok(());
                };
                Pending::Failed(Ready::WorkFinished(done))
            }
            Work::Create {
                id,
                which,
                ops,
                by,
                expires,
            } => {
                self.storage.observe(Observation::Create {
                    id,
                    sandbox: which.name(),
                    ops,
                    by,
                });
                let Err(error) = self.create(id, which, ops, by, expires) else {
                    return Ok(());
                };
                Pending::Failed(Ready::StartFailed(
                    id,
                    crate::sandbox::StartFailure::Released(error),
                ))
            }
            Work::Delete { .. } if self.provision.draining => return Ok(()),
            Work::Delete { id } => {
                let Err(error) = self.delete(id) else {
                    return Ok(());
                };
                Pending::Failed(Ready::Deleted(id, Err(error)))
            }
        };
        self.pending.push_back(pending);
        Ok(())
    }

    fn wait(&mut self, mut timeout: Duration, ready: &mut Vec<Ready>) -> Result<(), Stopped> {
        if self.disk.published() && self.storage.inject(SimulationFault::CrashAfterVerdict) {
            return Err(self.crash("the driver stopped after publishing its verdict"));
        }
        if !self.replies.is_empty() && self.storage.inject(SimulationFault::CrashAfterReply) {
            return Err(self.crash("the driver stopped after the agent received its reply"));
        }
        if let Some(fault @ SimulationFault::CrashAfterCheckpoint) = self.storage.fault.get()
            && self.has_checkpoint()
            && self.storage.inject(fault)
        {
            return Err(self.crash("the driver stopped after checkpointing a pending create"));
        }
        self.tick()?;
        let [_, start, _, _, kind, ..] = self.schedule.to_be_bytes();
        self.check_interrupt(&mut timeout)?;
        if let Some(fault @ SimulationFault::HardEndAfter(at)) = self.storage.fault.get()
            && self.now() > at
            && self.storage.inject(fault)
        {
            self.delay = self.hard_end.saturating_sub(self.now());
            return Ok(());
        }
        self.guests(&mut timeout).map_err(|why| why.to_string())?;
        self.ready(&mut timeout, ready);
        // Retain a pending append until no provider error can discard the batch.
        let admission = self.admission(&mut timeout)?;
        let provider = self.advance(&mut timeout)?;
        if self.restarted() {
            return Err("the driver stopped before observing the provider's reply"
                .to_owned()
                .into());
        }
        self.completions(start, kind, &mut timeout, ready)?;
        self.tree_ready(&mut timeout, ready);
        self.model_ready(&mut timeout, ready);
        ready.extend(admission);
        ready.extend(provider);
        self.delay = if ready.is_empty() {
            timeout
        } else {
            Duration::ZERO
        };
        Ok(())
    }

    fn read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize> {
        let limit = self.fragment(buf.len());
        let read = self.peer(id)?.read(&mut buf[..limit]);
        if let Ok(count) = read {
            self.storage
                .observe(Observation::Read(id, buf[..count].to_vec()));
        } else {
            self.storage
                .observe(Observation::Blocked(id, Interest::Read));
        }
        read
    }

    fn write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        let count = self.fragment(bytes.len());
        if count == 0 {
            self.storage
                .observe(Observation::Blocked(id, Interest::Write));
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let peer = self.peers.get_mut(&id).ok_or(io::ErrorKind::NotConnected)?;
        peer.write(bytes, count)
    }

    fn interest(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()> {
        self.peer(id)?.interest = interest;
        Ok(())
    }

    fn hold_connection(&mut self, id: u64) -> io::Result<()> {
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.interest = None;
        }
        Ok(())
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        self.storage.observe(Observation::Close(id));
        if let Some(failure) = self.provision.listeners.cancel(id) {
            self.pending.push_front(Pending::Failed(failure));
        }
        self.provision.admissions.cancel(id);
        self.cancel_inspection(id);
        if let Some(job) = self.provision.active.get_mut(&id) {
            job.cancel();
        } else if let Some(active) = self.cloud.jobs.get_mut(&id) {
            active.cancel();
        } else if let Some(reason) = self.provision.stopped(id, self.now()) {
            if let Some(event) = self.dispose(id, &reason).map_err(io::Error::other)? {
                self.pending.push_front(Pending::Failed(event));
            }
        } else if let Some(peer) = self.peers.get_mut(&id) {
            peer.close();
        }
        Ok(())
    }
}

struct Memory {
    dispatched: Cell<usize>,
    crashed: Cell<bool>,
    interrupted: Cell<bool>,
    fault: Cell<Option<SimulationFault>>,
    clock: stdx::time::Virtual,
    trace: RefCell<Vec<(Duration, Observation)>>,
    bytes: RefCell<Vec<u8>>,
    durable: Cell<usize>,
    payloads: RefCell<BTreeMap<Sha256Digest, Bytes>>,
}

impl Memory {
    fn observe(&self, event: Observation) {
        self.trace.borrow_mut().push((self.clock.now(), event));
    }

    fn interrupt(&self, fault: SimulationFault) {
        if self.inject(fault) {
            self.interrupted.set(true);
        }
    }

    fn inject(&self, fault: SimulationFault) -> bool {
        if self.fault.get() != Some(fault) {
            return false;
        }
        self.fault.set(None);
        self.observe(Observation::Injected(fault));
        true
    }

    fn load(&self, payload: PayloadRef) -> Result<Bytes, String> {
        let mut payloads = self.payloads.borrow_mut();
        if payloads.len() > 1 && self.inject(SimulationFault::SwapPayload) {
            let mut bytes = payloads
                .remove(&payload.digest)
                .ok_or("the payload is missing")?;
            let other = payloads.values_mut().next().ok_or("no other output")?;
            std::mem::swap(&mut bytes, other);
            payloads.insert(payload.digest.clone(), bytes);
        }
        let bytes = payloads
            .get(&payload.digest)
            .ok_or("the payload is missing")?;
        let stored = Stored::in_dir(Path::new("payloads"), payload);
        let mut source = bytes.as_ref();
        record::read_payload(&stored, |chunk| {
            if self.inject(SimulationFault::Load) {
                return Err(io::Error::other("the payload could not be read"));
            }
            io::Read::read(&mut source, chunk)
        })
        .map(Vec::into_boxed_slice)
    }
}

struct Record {
    log: Encoder<Rc<Memory>>,
    events: Vec<(Duration, Event, Vec<Action>)>,
}

impl Journal for Record {
    fn encoder(&mut self) -> &mut Encoder<impl Storage> {
        &mut self.log
    }

    fn observe(&mut self, at: Duration, event: &Event, actions: &[Action]) {
        self.events.push((at, event.clone(), actions.to_vec()));
    }
}
