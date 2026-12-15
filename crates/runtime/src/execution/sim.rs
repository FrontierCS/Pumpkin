//! A deterministic provider and sandbox sockets driven by the production owner.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use decision::{Action, Caller, Event, JobId, Outcome, PayloadRef};
use files::Files;
use gateway::{ModelRequest, RefusedOp};
use placement::Placed;
use provider::{RunTag, Simulated, UnixTime};
use sandbox::Sandbox;
use schema::ir::{Name, Sha256Digest};
use schema::sandbox::op::{OpReply, Receipt};
use schema::workflow::Workflow;
use stdx::reactor::Interest;

use super::provision::{Live, Provision};
use super::{
    Bytes, Endpoint, Entry, Io, Journal, Owner, Ready, Results, Shutdown, Stopped, Which, Work,
};
use crate::log::{Encoder, Failure, Storage};
use crate::record::claim::Claim;
use crate::record::{self, Stored, reference};

mod assets;
mod cloud;
mod disk;
mod files;
mod sandbox;
mod schedule;
mod service;
mod upstream;

pub use schedule::{ReapCrash, Schedule, SimulationFault};

#[derive(Clone, Debug)]
pub struct OutputCall {
    pub grant: Name,
    pub arguments: BTreeMap<Name, String>,
    pub payload: Vec<u8>,
}

impl OutputCall {
    pub fn submit(grant: Name, payload: Vec<u8>, finalize: bool) -> Self {
        Self {
            grant,
            arguments: BTreeMap::from([(Name::from_static("finalize"), finalize.to_string())]),
            payload,
        }
    }
}

/// What the first agent does in addition to its output calls.
pub enum SimulationScript<'a> {
    Direct,
    /// Start two output calls together and wait for both replies.
    Race,
    /// Call each named job with the first payload and await its result before the output calls.
    Jobs(Vec<Name>),
    /// After the first save, request a model response and continue on success.
    Model {
        routes: crate::ModelRoutes<'a>,
        request: ModelRequest,
        /// Expected path and query and hash of the body after routing.
        upstream_path: String,
        upstream_body_sha256: [u8; 32],
        /// HTTP fragments per attempt, timed from receipt of the complete request.
        responses: Vec<Vec<(Duration, Vec<u8>)>>,
    },
}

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
    JobRead(u64),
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
    Published,
    Close(u64),
    Delete(u64),
    Deleted(u64),
    FinishWork,
}

struct Script {
    outputs: Vec<OutputCall>,
    plan: Plan,
}

enum Plan {
    Direct,
    Race,
    Jobs(Vec<Name>),
    Model(Model),
}

struct Model {
    request: ModelRequest,
    upstream_path: String,
    upstream_body_sha256: [u8; 32],
    attempts: u32,
}

enum Pending {
    Load(JobId, PayloadRef),
    Append(Vec<u8>, bool),
    Failed(Ready),
}

pub(super) struct World<'w> {
    placed: &'w Placed,
    provider: &'w dyn Simulated,
    seed: u64,
    admissions: cloud::Admissions<'w>,
    cleanup: Option<super::cleanup::Cleanup>,
    reap: Option<ReapCrash>,
    before_reap: Option<BTreeMap<PathBuf, Vec<u8>>>,
    provision: Provision<'w>,
    run: RunTag,
    live: BTreeMap<u64, Live>,
    arrivals: BTreeMap<u64, Duration>,
    fragments: u64,
    schedule: u64,
    storage: Rc<Memory>,
    scripts: BTreeMap<u64, Script>,
    model_files: Rc<RefCell<crate::model::Memory>>,
    responses: VecDeque<Vec<(Duration, Vec<u8>)>>,
    upstreams: BTreeMap<u64, upstream::Socket>,
    images: Option<schema::workflow::ByRole<provider::ImageRef>>,
    assets: crate::sandbox::assets::Held,
    pending: VecDeque<Pending>,
    logged: Vec<Entry>,
    peers: BTreeMap<u64, Sandbox>,
    // Only the observer maps provider receipts back to pre-crash slot numbers.
    resources: BTreeMap<(Name, String), u64>,
    snapshots: BTreeMap<u64, BTreeMap<PathBuf, Vec<u8>>>,
    deleted: Vec<u64>,
    replies: Vec<OpReply>,
}

impl<'w> World<'w> {
    pub(super) fn new(
        seed: u64,
        outputs: Vec<Vec<OutputCall>>,
        placed: &'w Placed,
        provider: &'w impl Simulated,
        run: RunTag,
        fault: Option<SimulationFault>,
    ) -> Result<Self, String> {
        let clock = provider.clock();
        if !clock.now().is_zero() {
            return Err("simulation needs a fresh provider with its clock at zero".into());
        }
        let workflow = placed.workflow();
        if outputs.len() != workflow.agents().len() {
            return Err("supply one sequence of output calls per agent".into());
        }
        let storage = Rc::new(Memory {
            clock,
            fault: Cell::new(fault),
            ..Memory::default()
        });
        // StartAgents issues all the agent creates in declaration order before any jobs.
        let mut scripts = BTreeMap::new();
        for (index, outputs) in outputs.into_iter().enumerate() {
            if outputs.is_empty() {
                return Err("each agent needs at least one output call".into());
            }
            scripts.insert(
                index as u64,
                Script {
                    outputs,
                    plan: Plan::Direct,
                },
            );
        }
        Ok(Self {
            placed,
            provider,
            seed,
            admissions: cloud::Admissions::default(),
            cleanup: None,
            reap: None,
            before_reap: None,
            provision: Provision::new(BTreeMap::new(), placed),
            run,
            live: BTreeMap::new(),
            arrivals: BTreeMap::new(),
            fragments: seed,
            schedule: seed ^ 0x437b_9859_6575_7ef9,
            scripts,
            model_files: Rc::default(),
            responses: VecDeque::new(),
            upstreams: BTreeMap::new(),
            storage,
            images: None,
            assets: BTreeMap::new(),
            pending: VecDeque::new(),
            logged: Vec::new(),
            peers: BTreeMap::new(),
            resources: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            deleted: Vec::new(),
            replies: Vec::new(),
        })
    }

    pub(super) fn script<'a>(
        &mut self,
        script: SimulationScript<'a>,
    ) -> Result<Option<crate::ModelRoutes<'a>>, String> {
        let agent = self
            .scripts
            .get_mut(&0)
            .ok_or("a simulation needs an agent")?;
        match script {
            SimulationScript::Direct => {}
            SimulationScript::Jobs(grants) => agent.plan = Plan::Jobs(grants),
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

    pub(super) fn start(
        &mut self,
        actions: &[Action],
        assets: Vec<crate::log::AssetPublished>,
    ) -> Result<Record<'w>, String> {
        let placed = self.placed;
        let mut log = Encoder::new("log.jsonl".into(), Rc::clone(&self.storage), assets);
        // Production writes and syncs run_started before handing off to the owner.
        let epoch = UnixTime::after_epoch(Duration::ZERO);
        log.start(placed.workflow(), epoch, decision::lasts(placed), actions)?;
        let line = self.storage.bytes.borrow().clone();
        self.storage.observe(Observation::Append {
            line,
            durable: self.storage.durable.get() != 0,
        });
        self.storage.observe(Observation::Appended);
        Ok(Record {
            workflow: placed.workflow(),
            storage: Rc::clone(&self.storage),
            log,
            files: Files::default(),
            events: Vec::new(),
        })
    }

    pub(super) fn restarted(&self) -> bool {
        self.storage.crashed.get()
    }

    pub(super) fn settle(
        &mut self,
        record: &mut Record<'_>,
        owner: &mut Owner<'_, Files>,
    ) -> Result<(), String> {
        let mut late = None;
        while let Some(work) = self.pending.pop_front() {
            if let Pending::Append(line, durable) = work {
                assert!(late.is_none(), "only one append can be outstanding");
                late = Some(self.append(&line, durable));
            }
        }
        owner.settle(&mut record.log, late, &mut self.logged)
    }

    pub(super) fn report(
        mut self,
        record: Option<Record<'_>>,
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
            let mut files = record.files.contents();
            files.append(&mut self.model_files.borrow_mut().files);
            files.insert("log.jsonl".into(), self.storage.bytes.take());
            (files, record.events)
        } else {
            (BTreeMap::new(), Vec::new())
        };
        let mut sandboxes = self.snapshots;
        sandboxes.extend(self.peers.iter().map(|(&id, peer)| (id, peer.contents())));
        let mut disk = self.storage.disk.take();
        disk.complete(
            self.placed.workflow(),
            outcome.as_ref(),
            cleanup_error.as_ref(),
            crashed,
        )?;
        files.extend(disk.into_files());
        Ok(Report {
            outcome,
            cleanup_error,
            trace: self.storage.trace.take(),
            files,
            before_reap: self.before_reap,
            durable: self.storage.durable.get(),
            sandboxes,
            live: self.resources.into_values().collect(),
            deleted: self.deleted,
            replies: self.replies,
            payloads: self.storage.payloads.take(),
            events,
        })
    }

    fn flush(&mut self, record: &mut Record<'_>, stopped: Option<&Stopped>) -> Result<(), String> {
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
        self.fragments = self
            .fragments
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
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

    fn append(&mut self, line: &[u8], durable: bool) -> Result<(), Failure> {
        self.storage.append(line).map_err(Failure::Append)?;
        if durable {
            self.storage.sync().map_err(Failure::Sync)?;
        }
        self.storage.observe(Observation::Appended);
        Ok(())
    }

    fn complete(&mut self, work: Pending) -> Ready {
        match work {
            Pending::Load(job, payload) => Ready::Loaded(job, self.storage.load(payload)),
            Pending::Append(line, durable) => Ready::Appended(self.append(&line, durable)),
            Pending::Failed(failed) => failed,
        }
    }

    fn tick(&mut self) {
        // A compute-only turn must still move the clock towards pending deadlines.
        self.schedule = self
            .schedule
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let delay = self.schedule.to_be_bytes()[0];
        self.storage
            .clock
            .elapse(Duration::from_nanos(500 + u64::from(delay) * 4));
    }
}

impl Shutdown for World<'_> {
    fn stop_work(&mut self, keep: &BTreeSet<u64>) -> io::Result<()> {
        self.provision.draining = true;
        for (&id, peer) in &mut self.peers {
            if !keep.contains(&id) {
                peer.close();
            }
        }
        Ok(())
    }

    fn wait_for_cleanup(&mut self, timeout: Duration) -> io::Result<Vec<u64>> {
        let until = self.now().saturating_add(timeout);
        self.tick();
        let mut left = until.saturating_sub(self.now());
        self.guests(&mut left)?;
        let mut ready = Vec::new();
        self.ready(&mut left, &mut ready);
        if ready.is_empty() {
            self.storage.clock.elapse(left);
        }
        Ok(ready
            .into_iter()
            .filter_map(|event| match event {
                Ready::Socket(id) => Some(id),
                _ => None,
            })
            .collect())
    }
}

impl Io for World<'_> {
    fn exchange(&self, number: u64) -> Box<dyn crate::model::Captured> {
        crate::model::simulated(
            Rc::clone(&self.model_files),
            number,
            self.storage.clock.clone(),
        )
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
        let Some(Plan::Model(model)) = self.scripts.get(&0).map(|script| &script.plan) else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        self.upstreams
            .get_mut(&id)
            .ok_or(io::ErrorKind::NotConnected)?
            .write(now, &bytes[..count], model)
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
            Work::Load { job, payload } => {
                self.storage.observe(Observation::Load {
                    id: job.0,
                    payload: payload.clone(),
                });
                Pending::Load(job, payload)
            }
            Work::Append { line, durable } => {
                self.storage.observe(Observation::Append {
                    line: line.clone(),
                    durable,
                });
                if durable && !self.storage.payloads.borrow().is_empty() {
                    self.storage.interrupt(SimulationFault::InterruptAppend);
                }
                Pending::Append(line, durable)
            }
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
        if self.storage.disk.borrow().verdict().is_some()
            && self.storage.inject(SimulationFault::CrashAfterVerdict)
        {
            return Err(self.crash("the driver stopped after publishing its verdict"));
        }
        if !self.replies.is_empty() && self.storage.inject(SimulationFault::CrashAfterReply) {
            return Err(self.crash("the driver stopped after the agent received its reply"));
        }
        if let Some(fault @ SimulationFault::CrashAfterCheckpoint) = self.storage.fault.get()
            && self
                .provision
                .active
                .values()
                .any(|job| job.start().is_some_and(|start| start.claim.is_some()))
            && self.storage.inject(fault)
        {
            return Err(self.crash("the driver stopped after checkpointing a pending create"));
        }
        self.tick();
        let [_, start, _, _, kind, ..] = self.schedule.to_be_bytes();
        if let Some(fault @ SimulationFault::InterruptAfter(at)) = self.storage.fault.get()
            && self.now() > at
        {
            self.storage.interrupt(fault);
        }
        if self.storage.interrupted.get() {
            return Err(Stopped::Interrupted(crate::Signal::Term));
        }
        if let Some(fault @ SimulationFault::HardEndAfter(at)) = self.storage.fault.get()
            && self.now() > at
            && self.storage.inject(fault)
        {
            self.storage
                .clock
                .elapse(decision::lasts(self.placed).saturating_sub(self.now()));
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
        if !self.pending.is_empty() && (ready.is_empty() || kind >= 64) {
            let index = usize::from(start) % self.pending.len();
            let work = self
                .pending
                .remove(index)
                .ok_or_else(|| "missing scheduled operation".to_owned())?;
            let completion = self.complete(work);
            if kind >= 128 {
                ready.clear();
            }
            ready.insert(0, completion);
        }
        while let Some(Pending::Failed(event)) = self
            .pending
            .pop_front_if(|item| matches!(item, Pending::Failed(_)))
        {
            ready.push(event);
        }
        ready.extend(admission);
        ready.extend(provider);
        if ready.is_empty() {
            self.storage.clock.elapse(timeout);
        }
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

    fn interest(&mut self, id: u64, interest: Interest) -> io::Result<()> {
        self.peer(id)?.interest = interest;
        Ok(())
    }

    fn cancel_load(&mut self, job: JobId) {
        self.pending
            .retain(|work| !matches!(work, Pending::Load(other,_) if *other==job));
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        self.storage.observe(Observation::Close(id));
        self.cancel_inspection(id);
        if let Some(job) = self.provision.active.get_mut(&id) {
            job.cancel();
        } else if let Some(reason) = self.provision.stopped(id, self.now()) {
            if let Some(event) = self.dispose(id, reason).map_err(io::Error::other)? {
                self.pending.push_front(Pending::Failed(event));
            }
        } else if let Some(peer) = self.peers.get_mut(&id) {
            peer.close();
        }
        Ok(())
    }
}

#[derive(Default)]
struct Memory {
    disk: RefCell<disk::Disk>,
    launches: RefCell<crate::sandbox::Inventory>,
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
        record::read_payload(&stored, bytes.as_ref()).map(Vec::into_boxed_slice)
    }
}

impl Storage for Rc<Memory> {
    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        // The owner stores the output immediately before logging its receipt.
        if !self.payloads.borrow().is_empty() && self.inject(SimulationFault::Append) {
            self.bytes
                .borrow_mut()
                .extend_from_slice(&bytes[..bytes.len() - 1]);
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.bytes.borrow_mut().extend_from_slice(bytes);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        if !self.payloads.borrow().is_empty() && self.inject(SimulationFault::Sync) {
            self.observe(Observation::SyncFailed {
                durable: self.durable.get(),
            });
            return Err(io::Error::other("the output receipt could not be synced"));
        }
        self.durable.set(self.bytes.borrow().len());
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes.borrow().len() as u64)
    }

    fn truncate(&mut self, size: u64) -> io::Result<()> {
        let len = usize::try_from(size).map_err(io::Error::other)?;
        let before = self.bytes.borrow().len();
        self.bytes.borrow_mut().truncate(len);
        self.observe(Observation::Truncated { before, after: len });
        Ok(())
    }
}

pub(super) struct Record<'w> {
    pub(super) files: Files,
    workflow: &'w Workflow,
    storage: Rc<Memory>,
    log: Encoder<Rc<Memory>>,
    events: Vec<(Duration, Event, Vec<Action>)>,
}

impl Journal for Record<'_> {
    fn publish(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        if self.storage.inject(SimulationFault::Publish) {
            return Err("the verdict could not be published".to_owned());
        }
        self.storage.disk.borrow_mut().publish(&bytes, || {
            let lost = self.storage.inject(SimulationFault::LoseLinkedVerdict);
            self.storage.crashed.set(lost);
            lost
        })?;
        assert_eq!(self.storage.disk.borrow().verdict(), Some(bytes.as_slice()));
        self.storage.observe(Observation::Published);
        Ok(())
    }
    fn store(&mut self, bytes: &[u8], payload: &PayloadRef) -> Result<(), String> {
        if reference(bytes) != *payload {
            return Err("the stored output does not match its reference".into());
        }
        self.storage
            .payloads
            .borrow_mut()
            .insert(payload.digest.clone(), Bytes::from(bytes));
        Ok(())
    }

    fn entry(&mut self, entry: Entry) -> Result<(), String> {
        self.log.entry(entry)
    }

    fn refused(&mut self, caller: Caller, refused: &RefusedOp) -> Result<(), String> {
        self.log.refused(caller, refused)
    }

    fn event(
        &mut self,
        at: Duration,
        event: &Event,
        results: &Results,
        actions: &[Action],
        receipt: bool,
    ) -> Result<(), String> {
        self.log
            .event(self.workflow, at, event, results, actions, receipt)?;
        self.events.push((at, event.clone(), actions.to_vec()));
        Ok(())
    }

    fn begin(&mut self) {
        self.log.begin_batch();
    }

    fn batch(&mut self) -> (Vec<u8>, bool) {
        self.log.finish_batch()
    }

    fn complete(&mut self, result: Result<(), Failure>) -> Result<(), String> {
        self.log.complete(result)
    }
}
