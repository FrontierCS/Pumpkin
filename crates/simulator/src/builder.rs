//! The in-memory builder owns service capacity and cache. Drivers keep their own
//! job limits and own each lock until they collect the result or disappear.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroUsize;
use std::rc::Rc;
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
    Cached,
    Released,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Observation {
    pub(super) at: Duration,
    driver: usize,
    digest: Sha256Digest,
    pub(super) event: Event,
}

struct Builder(Rc<RefCell<State>>);

struct State {
    now: Duration,
    width: NonZeroUsize,
    duration: Duration,
    next_driver: usize,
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
    fn new(width: NonZeroUsize, duration: Duration) -> Self {
        Self(Rc::new(RefCell::new(State {
            now: Duration::ZERO,
            width,
            duration,
            next_driver: 0,
            holders: BTreeMap::new(),
            queue: VecDeque::new(),
            running: BTreeMap::new(),
            store: super::registry::Store::default(),
            cache: BTreeMap::new(),
            trace: Vec::new(),
        })))
    }

    fn submit(
        &self,
        placed: Placed,
        plan: Plan,
        jobs: NonZeroUsize,
    ) -> Result<Driver<Client>, Problems> {
        let index = self.0.borrow().next_driver;
        self.0.borrow_mut().next_driver += 1;
        let service = Client {
            index,
            world: Rc::clone(&self.0),
            live: Vec::new(),
            cancelled: false,
        };
        Driver::schedule(placed, plan.local()?, jobs, service)
    }

    fn due(&self) -> Option<Duration> {
        let state = self.0.borrow();
        if !state.queue.is_empty() && state.running.len() < state.width.get() {
            return Some(state.now);
        }
        state.running.values().copied().min()
    }

    fn advance(&self, now: Duration) {
        self.0.borrow_mut().advance(now);
    }
}

struct Prepared {
    digest: Sha256Digest,
    parents: BTreeMap<String, Sha256Digest>,
}

struct Built(Image);

impl AsRef<Image> for Built {
    fn as_ref(&self) -> &Image {
        &self.0
    }
}

struct Ticket {
    owner: Owner,
    digest: Sha256Digest,
    world: Rc<RefCell<State>>,
}

impl Ticket {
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

impl Drop for Ticket {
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

struct Client {
    index: usize,
    world: Rc<RefCell<State>>,
    live: Vec<Ticket>,
    cancelled: bool,
}

impl Service for Client {
    type Target = ();
    type Prepared = Prepared;
    type Built = Built;
    type Waiting = Ticket;

    fn prepare(&mut self, declared: Declared<'_, Prepared>) -> Result<Prepared, String> {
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
        Ok(self.world.borrow_mut().lookup(self.index, &prepared.digest))
    }

    fn start(&mut self, request: Request<'_, Self>) -> Result<Start<Self>, WaitError> {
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
                    world: Rc::clone(&self.world),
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
        self.cancelled.then(|| "the build was cancelled".to_owned())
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
        "base/Dockerfile" => b"FROM scratch\n",
        "solver/Dockerfile" => b"FROM base\nARG VARIANT\nENV VARIANT=$VARIANT\n",
        "judge/Dockerfile" => b"FROM scratch\nWORKDIR /workspace\n",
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Complete,
    CrashBeforePublish,
    CrashAfterPublish,
    CancelBuilder,
    CancelWaiter,
}

pub(super) struct BuiltTask {
    pub(super) peer: Option<Placed>,
    pub(super) store: super::registry::Store,
    pub(super) placed: Placed,
    pub(super) trace: Vec<Observation>,
}

pub(super) fn check(
    seed: u64,
    placed: Placed,
    plan: Plan,
    replay: impl Fn(bool) -> Plan,
) -> BuiltTask {
    let scenario = match seed % 5 {
        0 => Scenario::Complete,
        1 => Scenario::CrashBeforePublish,
        2 => Scenario::CrashAfterPublish,
        3 => Scenario::CancelBuilder,
        _ => Scenario::CancelWaiter,
    };
    let limits = seed / 5;
    let width = NonZeroUsize::new(1 + usize::from(limits & 1 != 0)).unwrap();
    let same = limits & 2 != 0;
    let delay = Duration::from_millis(7);
    let builder = Builder::new(width, delay);
    let jobs = NonZeroUsize::new(1 + usize::from(limits & 4 != 0)).unwrap();
    // The plan whose sources and placement the run holds must survive either failure.
    let survivor = usize::from(scenario != Scenario::CancelWaiter);
    let peer = replay(same);
    let [first, second] = if survivor == 0 {
        [plan, peer]
    } else {
        [peer, plan]
    };
    let mut first = builder.submit(placed.clone(), first, jobs).unwrap();
    let mut second = builder.submit(placed, second, jobs).unwrap();
    assert!(first.step().unwrap().is_none());
    assert!(second.step().unwrap().is_none());
    let mut now = delay.checked_sub(Duration::from_nanos(1)).unwrap();
    builder.advance(now);
    assert_eq!(builder.due(), Some(delay));
    let drivers = match scenario {
        Scenario::Complete => vec![first, second],
        Scenario::CrashBeforePublish | Scenario::CrashAfterPublish => {
            if scenario == Scenario::CrashAfterPublish {
                now = delay;
                builder.advance(now);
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
    };
    let mut workflows = drive(&builder, drivers, &mut now);
    let trace = std::mem::take(&mut builder.0.borrow_mut().trace);
    verify(
        &trace,
        scenario,
        jobs.get(),
        jobs.min(width).get(),
        same,
        delay,
        &workflows,
    );
    let placed = workflows.remove(&survivor).unwrap();
    warm(&builder, replay(true), jobs, &placed);
    let store = std::mem::take(&mut builder.0.borrow_mut().store);
    BuiltTask {
        peer: workflows.remove(&0),
        store,
        placed,
        trace,
    }
}

fn warm(builder: &Builder, plan: Plan, jobs: NonZeroUsize, placed: &Placed) {
    let mut warm = builder.submit(placed.clone(), plan, jobs).unwrap();
    assert_eq!(*placed, warm.step().unwrap().unwrap().unwrap());
    let state = builder.0.borrow();
    assert!(state.holders.is_empty() && state.queue.is_empty());
    // Hits on the two roots skip their dependencies.
    assert_eq!(state.trace.len(), 2);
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
}

fn drive(
    builder: &Builder,
    mut drivers: Vec<Driver<Client>>,
    now: &mut Duration,
) -> BTreeMap<usize, Placed> {
    let mut workflows = BTreeMap::new();
    for _ in 0..8 {
        builder.advance(*now);
        drivers.retain_mut(|driver| {
            if let Some(workflow) = driver.step().unwrap() {
                assert!(
                    workflows
                        .insert(driver.service.index, workflow.unwrap())
                        .is_none()
                );
                false
            } else {
                true
            }
        });
        if drivers.is_empty() {
            break;
        }
        *now = builder.due().unwrap_or(*now);
    }
    assert!(drivers.is_empty());
    assert!(builder.due().is_none());
    workflows
}

fn verify(
    trace: &[Observation],
    scenario: Scenario,
    jobs: usize,
    initial: usize,
    same: bool,
    delay: Duration,
    workflows: &BTreeMap<usize, Placed>,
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
    let both = scenario == Scenario::Complete;
    assert_eq!(published.len(), if both && !same { 4 } else { 3 });
    assert!(published.iter().all(|entry| entry.at >= delay));
    let expected_hits = match scenario {
        Scenario::Complete if same => 3,
        Scenario::Complete => 2,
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
    assert_eq!(workflows.len(), if both { 2 } else { 1 });
    if both {
        let (judge, agents) = workflows[&0].workflow().ir().roles.split_last().unwrap();
        let (other, peers) = workflows[&1].workflow().ir().roles.split_last().unwrap();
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
        Scenario::CancelWaiter | Scenario::Complete => assert_eq!(winners, 3),
    }
}
