//! The in-memory builder owns service capacity and cache. Drivers keep their own
//! job limits and own each lock until they collect the result or disappear.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroUsize;
use std::time::Duration;

use lang::{Declared, Plan, Problems};
use placement::Placed;
use runtime::build::{Driver, Request, Service, Start};
use schema::ir::{Image, Sha256Digest};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use stdx::WaitError;
use stdx::slots::{Claim, claim};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Event {
    Locked,
    Contended,
    Queued,
    Started,
    Uploaded,
    Published,
    Lost,
    Cached,
    Released,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Observation {
    pub(super) at: Duration,
    pub(super) driver: usize,
    pub(super) digest: Sha256Digest,
    pub(super) event: Event,
}

// Drivers retain their services across turns. Dropping a ticket can release
// a lock from inside a driver step or when an entire driver disappears.
pub(super) struct Builder(RefCell<State>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Failure {
    Prepare,
    Probe,
    Start,
    Cancel,
}

impl Failure {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Prepare => "failed to read the image context",
            Self::Probe => "failed to query the build cache",
            Self::Start => "failed to start the builder",
            Self::Cancel => "the build was cancelled",
        }
    }
}

struct State {
    failures: BTreeMap<usize, Failure>,
    now: Duration,
    width: NonZeroUsize,
    duration: Duration,
    holders: BTreeMap<Sha256Digest, Owner>,
    queue: VecDeque<Sha256Digest>,
    running: BTreeMap<Sha256Digest, Duration>,
    store: super::registry::Store,
    cache: BTreeMap<Sha256Digest, Image>,
    trace: Vec<Observation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Owner {
    driver: usize,
    node: usize,
}

impl State {
    fn observe(&mut self, driver: usize, digest: &Sha256Digest, event: Event) {
        self.trace.push(Observation {
            at: self.now,
            driver,
            digest: digest.clone(),
            event,
        });
    }

    fn dispatch(&mut self) {
        while self.running.len() < self.width.get()
            && let Some(digest) = self.queue.pop_front()
        {
            let driver = self.holders[&digest].driver;
            self.observe(driver, &digest, Event::Started);
            self.store.upload(&digest);
            self.observe(driver, &digest, Event::Uploaded);
            self.running
                .insert(digest, self.now.saturating_add(self.duration));
        }
    }

    fn advance(&mut self, now: Duration) {
        assert!(now >= self.now);
        self.dispatch();
        while let Some((digest, &by)) = self.running.iter().min_by_key(|(_, by)| *by) {
            if by > now {
                break;
            }
            self.now = by;
            let digest = digest.clone();
            self.running.remove(&digest);
            let image = self.store.publish(&digest);
            self.observe(self.holders[&digest].driver, &digest, Event::Published);
            assert!(self.cache.insert(digest, image).is_none());
            self.dispatch();
        }
        self.now = now;
    }

    fn lookup(&mut self, driver: usize, digest: &Sha256Digest) -> Option<Built> {
        let image = oci::build::lookup(digest.hex(), ["sim/roles"], |_| {
            Ok(self.cache.get(digest).cloned())
        })
        .unwrap()?;
        self.observe(driver, digest, Event::Cached);
        Some(Built(image))
    }
}

impl Builder {
    pub(super) fn new(
        width: NonZeroUsize,
        duration: Duration,
        failures: BTreeMap<usize, Failure>,
    ) -> Self {
        Self(RefCell::new(State {
            failures,
            now: Duration::ZERO,
            width,
            duration,
            holders: BTreeMap::new(),
            queue: VecDeque::new(),
            running: BTreeMap::new(),
            store: super::registry::Store::default(),
            cache: BTreeMap::new(),
            trace: Vec::new(),
        }))
    }

    pub(super) fn submit(
        &self,
        index: usize,
        placed: Placed,
        plan: Plan,
        jobs: NonZeroUsize,
    ) -> Result<Driver<Client<'_>>, Problems> {
        let service = Client {
            index,
            world: &self.0,
            live: Vec::new(),
            cancelled: false,
        };
        Driver::schedule(placed, plan.local()?, jobs, service)
    }

    pub(super) fn due(&self) -> Option<Duration> {
        let state = self.0.borrow();
        if !state.queue.is_empty() && state.running.len() < state.width.get() {
            return Some(state.now);
        }
        state.running.values().copied().min()
    }

    pub(super) fn advance(&self, now: Duration) {
        self.0.borrow_mut().advance(now);
    }

    pub(super) fn observations(&self) -> Vec<Observation> {
        std::mem::take(&mut self.0.borrow_mut().trace)
    }

    pub(super) fn verify(&self, placed: &Placed) {
        let state = self.0.borrow();
        for role in &placed.workflow().ir().roles {
            state.store.verify(&role.image, None).unwrap();
        }
    }

    pub(super) fn finish(self) -> super::registry::Store {
        let state = self.0.into_inner();
        assert!(state.holders.is_empty() && state.running.is_empty() && state.queue.is_empty());
        assert!(state.failures.is_empty());
        for image in state.cache.values() {
            state.store.verify(image, None).unwrap();
        }
        state.store
    }
}

pub(super) struct Prepared {
    digest: Sha256Digest,
    parents: BTreeMap<String, Sha256Digest>,
}

pub(super) struct Built(Image);

impl AsRef<Image> for Built {
    fn as_ref(&self) -> &Image {
        &self.0
    }
}

pub(super) struct Ticket<'w> {
    owner: Owner,
    digest: Sha256Digest,
    world: &'w RefCell<State>,
}

impl Ticket<'_> {
    fn lock(&self) -> bool {
        let mut state = self.world.borrow_mut();
        let held = if let std::collections::btree_map::Entry::Vacant(entry) =
            state.holders.entry(self.digest.clone())
        {
            entry.insert(self.owner);
            true
        } else {
            false
        };
        state.observe(
            self.owner.driver,
            &self.digest,
            if held {
                Event::Locked
            } else {
                Event::Contended
            },
        );
        held
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut state = self.world.borrow_mut();
        if state.holders.get(&self.digest) != Some(&self.owner) {
            return;
        }
        state.holders.remove(&self.digest);
        state.queue.retain(|digest| digest != &self.digest);
        state.running.remove(&self.digest);
        state.observe(self.owner.driver, &self.digest, Event::Released);
    }
}

pub(super) struct Client<'w> {
    index: usize,
    world: &'w RefCell<State>,
    live: Vec<Ticket<'w>>,
    cancelled: bool,
}

impl Client<'_> {
    fn inject(&self, fault: Failure) -> bool {
        let mut state = self.world.borrow_mut();
        if state.failures.get(&self.index) != Some(&fault) {
            return false;
        }
        state.failures.remove(&self.index);
        true
    }
}

impl<'w> Service for Client<'w> {
    type Target = ();
    type Prepared = Prepared;
    type Built = Built;
    type Waiting = Ticket<'w>;

    fn prepare(&mut self, declared: Declared<'_, Prepared>) -> Result<Prepared, String> {
        if self.inject(Failure::Prepare) {
            return Err(Failure::Prepare.reason().to_owned());
        }
        let recipe = declared.recipe;
        let parents = declared
            .contexts
            .into_iter()
            .map(|(name, parent)| (name.to_owned(), parent.digest.clone()))
            .collect();
        // Virtual contexts are immutable and addressed by label. Include all
        // build arguments and prepared parent digests, independent of plan order.
        let inputs = serde_json::to_vec(&(
            &recipe.context,
            &recipe.recipe,
            dockerfile(recipe),
            &recipe.mounts,
            recipe.target.as_ref().map(recipe::Stage::as_str),
            &recipe.args,
            &parents,
        ))
        .map_err(|error| error.to_string())?;
        Ok(Prepared {
            digest: Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(inputs))),
            parents,
        })
    }

    fn probe(&mut self, prepared: &Prepared, (): &()) -> Result<Option<Built>, String> {
        if self.inject(Failure::Probe) {
            return Err(Failure::Probe.reason().to_owned());
        }
        Ok(self.world.borrow_mut().lookup(self.index, &prepared.digest))
    }

    fn start(&mut self, request: Request<'_, Self>) -> Result<Start<Self>, WaitError> {
        if self.inject(Failure::Start) {
            return Err(WaitError::Failed(Failure::Start.reason().to_owned()));
        }
        if self.inject(Failure::Cancel) {
            self.cancelled = true;
        }
        if self.cancelled {
            return Err(WaitError::Interrupted);
        }
        let ticket = match request {
            Request::Ready(ready) => {
                let state = self.world.borrow();
                assert_eq!(ready.declared.contexts.len(), ready.prepared.parents.len());
                for (name, image) in ready.declared.contexts {
                    let parent = &ready.prepared.parents[name];
                    assert_eq!(image.as_ref(), &state.cache[parent], "build context {name}");
                }
                Ticket {
                    owner: Owner {
                        driver: self.index,
                        node: ready.index,
                    },
                    digest: ready.prepared.digest,
                    world: self.world,
                }
            }
            Request::Retry(_, ticket) => ticket,
        };
        match claim(
            ticket,
            |pending| Ok(pending.lock()),
            |pending| Ok(self.world.borrow_mut().lookup(self.index, &pending.digest)),
        )? {
            Claim::Waiting(ticket) => Ok(Start::Waiting(ticket)),
            Claim::Cached(built) => Ok(Start::Cached(built)),
            Claim::Held(ticket) => {
                let mut service = self.world.borrow_mut();
                service.observe(self.index, &ticket.digest, Event::Queued);
                service.queue.push_back(ticket.digest.clone());
                service.dispatch();
                self.live.push(ticket);
                Ok(Start::Running)
            }
        }
    }

    fn finish(&mut self) -> Option<(usize, Result<Built, String>)> {
        let (index, image) = self.live.iter().enumerate().find_map(|(i, ticket)| {
            self.world
                .borrow()
                .cache
                .get(&ticket.digest)
                .cloned()
                .map(|image| (i, image))
        })?;
        let ticket = self.live.remove(index);
        let metadata =
            serde_json::to_vec(&serde_json::json!({"containerimage.digest": image})).unwrap();
        let result = oci::build::parse_metadata_digest(&metadata, "metadata.json");
        Some((ticket.owner.node, result.map(Built)))
    }

    fn interrupted(&mut self) -> Option<String> {
        self.cancelled.then(|| Failure::Cancel.reason().to_owned())
    }

    fn cancel(&mut self) -> Vec<usize> {
        self.live
            .drain(..)
            .map(|ticket| ticket.owner.node)
            .collect()
    }
}

fn dockerfile(recipe: &lang::Recipe) -> &'static [u8] {
    match recipe.recipe.as_str() {
        "root/Dockerfile" => b"FROM scratch\nWORKDIR /input\n",
        "base/Dockerfile" => b"FROM scratch\n",
        "solver/Dockerfile" => b"FROM base\nARG VARIANT\nENV VARIANT=$VARIANT\n",
        "judge/Dockerfile" => b"FROM scratch\nWORKDIR /workspace\n",
        "merge/Dockerfile" => {
            b"FROM left\nCOPY --from=right /input /output\nARG VARIANT\nENV VARIANT=$VARIANT\n"
        }
        file => unreachable!("no such recipe {file}"),
    }
}

pub(super) fn recipe(recipe: &lang::Recipe, contexts: &[&str]) -> Vec<String> {
    let given = recipe::Given {
        target: recipe.target.clone(),
        args: recipe.args.clone(),
        contexts: contexts.iter().map(|name| ((*name).into(), ())).collect(),
    };
    recipe::check(recipe.recipe.as_str(), dockerfile(recipe), &given)
        .err()
        .into_iter()
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scenario {
    Complete,
    RetrySolver,
    CrashBeforePublish,
    CrashAfterPublish,
    CancelBuilder,
    CancelWaiter,
}

pub(super) struct BuiltTask {
    pub(super) store: super::registry::Store,
    pub(super) placed: Placed,
    pub(super) trace: Vec<Observation>,
}

pub(super) fn graph(
    placed: Placed,
    plan: Plan,
    repeat: Plan,
    width: NonZeroUsize,
    nodes: usize,
) -> BuiltTask {
    let builder = Builder::new(width, Duration::from_millis(3), BTreeMap::new());
    let mut driver = builder.submit(0, placed, plan, width).unwrap();
    let mut turns = 0;
    let placed = loop {
        if let Some(result) = driver.step().unwrap() {
            break result.unwrap();
        }
        turns += 1;
        assert!(turns <= nodes);
        builder.advance(builder.due().unwrap());
    };
    drop(driver);
    assert!(builder.due().is_none());
    let trace = builder.observations();
    assert_eq!(
        trace.iter().filter(|e| e.event == Event::Published).count(),
        nodes
    );
    warm(&builder, repeat, width, &placed);
    BuiltTask {
        store: builder.finish(),
        placed,
        trace,
    }
}

#[derive(Clone, Copy)]
pub(super) struct Competition {
    pub(super) scenario: Scenario,
    width: NonZeroUsize,
    jobs: NonZeroUsize,
    same: bool,
}

impl Competition {
    pub(super) fn draw(seed: u64) -> Self {
        use Scenario::{
            CancelBuilder, CancelWaiter, Complete, CrashAfterPublish, CrashBeforePublish,
        };
        let scenarios = [
            Complete,
            CrashBeforePublish,
            CrashAfterPublish,
            CancelBuilder,
            CancelWaiter,
        ];
        let index = usize::try_from(seed % scenarios.len() as u64).unwrap();
        let scenario = scenarios[index];
        let limits = seed / scenarios.len() as u64;
        let width = NonZeroUsize::new(1 + usize::from(limits & 1 != 0)).unwrap();
        let same = limits & 2 != 0;
        let jobs = NonZeroUsize::new(1 + usize::from(limits & 4 != 0)).unwrap();
        // With two job slots but one builder, the distinct solver builds run
        // in sequence. The second driver can disappear after the first finishes.
        let scenario = if scenario == Complete && !same && jobs > width && limits & 8 != 0 {
            Scenario::RetrySolver
        } else {
            scenario
        };
        Self {
            scenario,
            width,
            jobs,
            same,
        }
    }
}

pub(super) fn check(
    competition: Competition,
    placed: Placed,
    plan: Plan,
    replay: impl Fn(bool) -> Plan,
    overlap: impl FnOnce(&mut Builds<'_>, bool),
) -> BuiltTask {
    let Competition {
        scenario,
        width,
        jobs,
        same,
    } = competition;
    let delay = Duration::from_millis(7);
    let builder = Builder::new(width, delay, BTreeMap::new());
    // The plan whose sources and placement the run holds must survive either failure.
    let survivor = usize::from(scenario != Scenario::CancelWaiter);
    let peer = replay(same);
    let [first, second] = if survivor == 0 {
        [plan, peer]
    } else {
        [peer, plan]
    };
    let retry = (scenario == Scenario::RetrySolver).then(|| Retry {
        placed: placed.clone(),
        plan: replay(true),
        jobs,
    });
    let drivers = contend(&builder, placed, [first, second], jobs, scenario, delay);
    let mut results = [None, None];
    let mut builds = Builds {
        builder: &builder,
        drivers,
        slots: results.each_mut().map(Some),
        turns: 0,
        retry,
    };
    if matches!(scenario, Scenario::Complete | Scenario::RetrySolver) {
        overlap(&mut builds, same);
    }
    let mut now = builds.start();
    while !builds.drivers.is_empty() {
        now = builds.advance(now, |_, _, _| {}).unwrap_or(now);
    }
    assert!(builder.due().is_none());
    assert!(builds.retry.is_none());
    drop(builds);
    let trace = builder.observations();
    verify(
        &trace,
        scenario,
        jobs.get(),
        jobs.min(width).get(),
        same,
        delay,
        &results,
    );
    let placed = results[survivor].take().unwrap();
    assert_eq!(warm(&builder, replay(true), jobs, &placed), 2);
    let store = builder.finish();
    BuiltTask {
        store,
        placed,
        trace,
    }
}

fn contend(
    builder: &Builder,
    placed: Placed,
    [first, second]: [Plan; 2],
    jobs: NonZeroUsize,
    scenario: Scenario,
    delay: Duration,
) -> Vec<Driver<Client<'_>>> {
    let mut first = builder.submit(0, placed.clone(), first, jobs).unwrap();
    let mut second = builder.submit(1, placed, second, jobs).unwrap();
    assert!(first.step().unwrap().is_none());
    assert!(second.step().unwrap().is_none());
    builder.advance(delay.checked_sub(Duration::from_nanos(1)).unwrap());
    assert_eq!(builder.due(), Some(delay));
    match scenario {
        Scenario::Complete | Scenario::RetrySolver => vec![first, second],
        Scenario::CrashBeforePublish | Scenario::CrashAfterPublish => {
            if scenario == Scenario::CrashAfterPublish {
                builder.advance(delay);
                // Publication precedes the winning driver's receipt and lock release.
                assert!(second.step().unwrap().is_none());
            }
            drop(first);
            vec![second]
        }
        Scenario::CancelBuilder => {
            first.service.cancelled = true;
            assert!(first.step().unwrap().unwrap().is_err());
            vec![second]
        }
        Scenario::CancelWaiter => {
            second.service.cancelled = true;
            assert!(second.step().unwrap().unwrap().is_err());
            vec![first]
        }
    }
}

fn warm(builder: &Builder, plan: Plan, jobs: NonZeroUsize, placed: &Placed) -> usize {
    let mut warm = builder.submit(2, placed.clone(), plan, jobs).unwrap();
    assert_eq!(*placed, warm.step().unwrap().unwrap().unwrap());
    let state = builder.0.borrow();
    assert!(state.holders.is_empty() && state.queue.is_empty());
    // Only workflow roots are probed when every lookup hits.
    assert!(state.trace.iter().all(|e| e.event == Event::Cached));
    let cached: BTreeSet<_> = state
        .trace
        .iter()
        .map(|entry| &state.cache[&entry.digest])
        .collect();
    let mut expected = BTreeSet::new();
    for role in &placed.workflow().ir().roles {
        expected.insert(&role.image);
        if let schema::ir::Runtime::Runner(runner) = &role.runtime {
            expected.extend(runner.companions.iter().map(|member| &member.image));
        }
    }
    assert_eq!(cached, expected);
    assert_eq!(state.trace.len(), expected.len());
    expected.len()
}

struct Retry {
    placed: Placed,
    plan: Plan,
    jobs: NonZeroUsize,
}

pub(super) struct Builds<'w> {
    builder: &'w Builder,
    drivers: Vec<Driver<Client<'w>>>,
    slots: [Option<&'w mut Option<Placed>>; 2],
    turns: usize,
    retry: Option<Retry>,
}

impl<'w> Builds<'w> {
    pub(super) fn start(&self) -> Duration {
        self.builder.0.borrow().now
    }

    pub(super) fn running(&self) -> bool {
        !self.builder.0.borrow().running.is_empty()
    }

    pub(super) fn advance(
        &mut self,
        now: Duration,
        mut ready: impl FnMut(usize, &'w Placed, bool),
    ) -> Option<Duration> {
        self.turns += 1;
        assert!(self.turns <= 8);
        self.builder.advance(now);
        if self.slots[0].is_none()
            && let Some(retry) = self.retry.take()
        {
            let lost = self.drivers.pop().unwrap();
            assert_eq!(lost.service.index, 1);
            assert_eq!(lost.service.live.len(), 1);
            let digest = &lost.service.live[0].digest;
            assert!(self.builder.0.borrow().running.contains_key(digest));
            self.builder.0.borrow_mut().observe(1, digest, Event::Lost);
            drop(lost);
            assert!(self.builder.due().is_none());
            let replacement = self
                .builder
                .submit(1, retry.placed, retry.plan, retry.jobs)
                .unwrap();
            self.drivers.push(replacement);
        }
        self.drivers.retain_mut(|driver| {
            let Some(workflow) = driver.step().unwrap() else {
                return true;
            };
            let index = driver.service.index;
            let placed = self.slots[index].take().unwrap().insert(workflow.unwrap());
            self.builder.verify(placed);
            ready(index, placed, self.builder.due().is_some());
            false
        });
        if self.drivers.is_empty() {
            return None;
        }
        let due = self.builder.due().unwrap_or(now);
        if self.slots[0].is_none() && self.retry.is_some() {
            return Some(now + due.checked_sub(now).unwrap() / 2);
        }
        Some(due)
    }
}

fn verify_retry(trace: &[Observation], expected: bool) {
    let lost = trace.iter().find(|entry| entry.event == Event::Lost);
    assert_eq!(lost.is_some(), expected);
    if let Some(lost) = lost {
        use Event::{Locked, Lost, Published, Queued, Released, Started, Uploaded};
        let stages = trace
            .iter()
            .filter(|e| e.digest == lost.digest && e.event != Event::Contended)
            .map(|e| e.event)
            .collect::<Vec<_>>();
        assert_eq!(
            stages,
            [
                Locked, Queued, Started, Uploaded, Lost, Released, Locked, Queued, Started,
                Uploaded, Published, Released
            ]
        );
    }
}

fn verify(
    trace: &[Observation],
    scenario: Scenario,
    jobs: usize,
    initial: usize,
    same: bool,
    delay: Duration,
    workflows: &[Option<Placed>; 2],
) {
    assert!(
        trace
            .iter()
            .any(|entry| entry.driver == 1 && entry.event == Event::Contended)
    );
    let published: Vec<_> = trace
        .iter()
        .filter(|entry| entry.event == Event::Published)
        .collect();
    let both = matches!(scenario, Scenario::Complete | Scenario::RetrySolver);
    assert_eq!(published.len(), if both && !same { 4 } else { 3 });
    assert!(published.iter().all(|entry| entry.at >= delay));
    verify_retry(trace, scenario == Scenario::RetrySolver);
    let expected_hits = match scenario {
        Scenario::Complete if same => 3,
        Scenario::Complete => 2,
        Scenario::RetrySolver => 4,
        Scenario::CrashAfterPublish => initial,
        _ => 0,
    };
    assert!(trace.is_sorted_by_key(|entry| entry.at));
    let at_start = |event| {
        trace
            .iter()
            .filter(|entry| entry.at.is_zero() && entry.event == event)
            .count()
    };
    assert_eq!(at_start(Event::Queued), jobs);
    assert_eq!(at_start(Event::Started), initial);
    assert_eq!(at_start(Event::Uploaded), initial);
    assert_eq!(
        trace
            .iter()
            .filter(|entry| entry.event == Event::Cached)
            .count(),
        expected_hits
    );
    assert_eq!(workflows.iter().flatten().count(), if both { 2 } else { 1 });
    if both {
        let [first, second] = workflows.each_ref().map(|w| w.as_ref().unwrap().workflow());
        let (judge, agents) = first.ir().roles.split_last().unwrap();
        let (other, peers) = second.ir().roles.split_last().unwrap();
        assert_eq!(judge.image, other.image);
        assert_eq!(agents.len(), peers.len());
        for (agent, peer) in agents.iter().zip(peers) {
            assert_eq!(agent.image == peer.image, same);
        }
    }
    let winners = published.iter().filter(|entry| entry.driver == 0).count();
    match scenario {
        Scenario::CrashBeforePublish | Scenario::CancelBuilder => assert_eq!(winners, 0),
        Scenario::CrashAfterPublish => assert_eq!(winners, initial),
        Scenario::CancelWaiter | Scenario::Complete | Scenario::RetrySolver => {
            assert_eq!(winners, 3);
        }
    }
}
