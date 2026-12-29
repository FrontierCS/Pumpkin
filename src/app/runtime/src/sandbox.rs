//! The one path every sandbox of a run starts on, and where each is recorded and deleted.
//!
//! [`Published`] holds what a run puts on its providers before the first start. [`Sandboxes`]
//! starts sandboxes from it and remembers each one it created, so that a delete is recorded
//! against the sandbox's own record, and [`sweep`] deletes whatever a provider still lists of
//! the run.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::Sender;
use std::time::Duration;

use carrier::{Dialer, Sockets};
use decision::{JobId, LeaseId};
use gateway::Arrival;
use placement::{ByProvider, Placed};
use provider::{
    Create, Created, Found, ImageRef, Meeting, Provider, Role, RunTag, SandboxId, SandboxdRef,
    Sweep, UnixTime,
};
use schema::ir::{Asset, Command, Image, JsonPointer, Name, User};
use schema::sandbox::{Launch, command_env, command_stderr, command_stdout, pumpkin_dir};
use schema::workflow::{
    AgentId, At, ByRole, ContainerId, OpPayloadLimit, ParseError, ParseErrors, RoleId, RunnerId,
    TargetId, Workflow,
};
use serde::{Deserialize, Deserializer, de};
use stdx::time::Clock as _;
use stdx::{Context, time};

use super::{Clock, Host, Input, Stopped, interruption, log, record};
use crate::record::SandboxState;

mod assets;
mod meets;

use assets::{Holding, holding};
pub use meets::Sessions;
use meets::{Companioned, Companions, Meets, Registrations, companioned};

/// Each phase's roles on `provider`, as the provider reserves them.
pub fn phases(placed: &Placed, provider: &Name) -> Vec<Vec<Role>> {
    let workflow = placed.workflow();
    (workflow.capacity().phases().into_iter())
        .map(|phase| {
            phase
                .iter()
                .filter(|(role, _)| placed.placement(**role).provider == *provider)
                .map(|(&role, &instances)| provider_role(workflow, role, instances))
                .collect::<Vec<_>>()
        })
        .filter(|phase| !phase.is_empty())
        .collect()
}

fn provider_role(workflow: &Workflow, role: RoleId, instances: NonZeroU32) -> Role {
    let sandbox = workflow.sandbox(role);
    Role {
        name: sandbox.name.clone(),
        user: sandbox.user,
        resources: sandbox.needs.resources(),
        instances,
        companions: workflow.companions(role).len(),
    }
}

pub struct Capable<'p> {
    companioned: Companioned,
    holding: Holding<'p>,
}

/// Refuses the workflow if `placed` could never run on `providers`, whatever other runs use. It
/// reserves nothing. `providers` has each provider that `placed` names.
///
/// The inner error lists each refusal at its place in the IR. The outer error is a refusal with no
/// place in the IR, such as a provider whose class offers what the provider can't give.
// A request that no resources could ever satisfy is refused as it is made, as Slurm fails a job
// whose request has a fundamental flaw:
// https://github.com/SchedMD/slurm/blob/4e8cf4192ade61024f04a1d466d4f97456d178bf/src/slurmctld/job_mgr.c#L5588-L5599
pub fn fits(
    placed: &Placed,
    providers: &ByProvider<&dyn Provider>,
) -> Result<Result<(), ParseErrors>, String> {
    let Capable { holding, .. } = capable(placed, providers)?;
    let mut refused = assets::unheld(placed, &holding);
    for (name, provider) in providers.iter() {
        if let Err(why) = provider.fits(&phases(placed, name)) {
            refused.push(ParseError {
                at: At {
                    ir: JsonPointer::root().token("roles"),
                    source: None,
                },
                message: format!("provider `{name}`: {why}"),
                label: None,
                why: Vec::new(),
                help: Vec::new(),
            });
        }
    }
    Ok(ParseErrors::check(refused))
}

pub fn capable<'p>(
    placed: &Placed,
    providers: &ByProvider<&'p dyn Provider>,
) -> Result<Capable<'p>, String> {
    Ok(Capable {
        companioned: companioned(placed, providers)?,
        holding: holding(placed, providers),
    })
}

/// What a run puts on each provider before any sandbox starts, and the directory of its sockets.
pub struct Published<'p> {
    providers: ByProvider<Hosting<'p>>,
    images: ByRole<ImageRef>,
    assets: assets::Held,
    companions: BTreeMap<RunnerId, Companions<'p>>,
    sockets: Sockets,
}

/// Starts, records and deletes the sandboxes of one run.
pub struct Sandboxes<'p, H: Host> {
    run: RunTag,
    placed: &'p Placed,
    providers: ByProvider<Hosting<'p>>,
    images: ByRole<ImageRef>,
    assets: assets::Held,
    companions: BTreeMap<RunnerId, Companions<'p>>,
    sockets: Sockets,
    record: &'p record::Active,
    logged: Sender<Input<H::Clock>>,
    // Every sandbox created, which tells a delete where the record keeps it. Shared by the
    // threads that start and delete sandboxes: the loop's and each child's.
    inventory: Mutex<Inventory<'p>>,
    // How long a start waits between its lists of its sandbox's provider.
    between_looks: Duration,
}

#[derive(Default)]
struct Inventory<'p> {
    created: Vec<Made<'p>>,
    // A provider can fail a create after allocating an instance whose ID it cannot return.
    unnamed: BTreeSet<&'p Name>,
}

#[derive(Clone)]
struct Made<'p> {
    on: &'p Name,
    id: SandboxId,
    which: Which,
    deleted: bool,
}

struct Hosting<'p> {
    provider: &'p dyn Provider,
    sandboxd: SandboxdRef,
    meets: Meets<'p>,
}

/// Whose sandbox: the agent's, a `work_phase` target's, a call's target, or an instance of a
/// lease's runner.
#[derive(Clone, Copy)]
pub enum Which {
    Agent(AgentId),
    Shared(TargetId),
    Call(JobId, TargetId, u32),
    Lease(LeaseId, RunnerId, u32),
}

impl Which {
    fn role(self) -> RoleId {
        match self {
            Self::Agent(agent) => agent.role(),
            Self::Shared(target) | Self::Call(_, target, _) => target.role(),
            Self::Lease(_, runner, _) => runner.role(),
        }
    }

    fn instance(self) -> u32 {
        match self {
            Self::Agent(_) | Self::Shared(_) => 0,
            Self::Call(_, _, instance) | Self::Lease(_, _, instance) => instance,
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Self::Agent(_) => "the agent's",
            Self::Shared(_) => "the shared role's",
            Self::Call(..) => "the job's",
            Self::Lease(..) => "the runner's",
        }
    }

    /// The sandbox's name, unique within its run.
    pub fn name(self) -> Name {
        let name = match self {
            Self::Agent(agent) => SandboxName::Agent(agent.role().index()),
            Self::Shared(target) => SandboxName::Shared(target.role().index()),
            Self::Call(job, ..) => SandboxName::Job(job.0),
            Self::Lease(lease, ..) => SandboxName::Lease(lease.0),
        };
        // A `Name` made of such parts, which couldn't fail, would be a `pub` item of the schema
        // for this one caller.
        let Ok(name) = Name::try_from(name.to_string()) else {
            unreachable!(
                "a sandbox's name within its run is no name, though it is a prefix \
                 `agent-`, `shared-`, `job-`, or `lease-` and decimal digits, at most 26 characters of \
                 the 64 that a name allows"
            )
        };
        name
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// A sandbox's name within its run, as [`Which::name`] makes it.
pub enum SandboxName {
    Agent(usize),
    Shared(usize),
    Job(u64),
    Lease(u64),
}

impl fmt::Display for SandboxName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(index) => write!(f, "agent-{index}"),
            Self::Shared(index) => write!(f, "shared-{index}"),
            Self::Job(job) => write!(f, "job-{job}"),
            Self::Lease(lease) => write!(f, "lease-{lease}"),
        }
    }
}

impl<'de> Deserialize<'de> for SandboxName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        let numbered = |prefix: &str| name.strip_prefix(prefix)?.parse().ok();
        if let Some(index) = name.strip_prefix("agent-").and_then(|n| n.parse().ok()) {
            Ok(Self::Agent(index))
        } else if let Some(index) = name.strip_prefix("shared-").and_then(|n| n.parse().ok()) {
            Ok(Self::Shared(index))
        } else if let Some(job) = numbered("job-") {
            Ok(Self::Job(job))
        } else if let Some(lease) = numbered("lease-") {
            Ok(Self::Lease(lease))
        } else {
            Err(de::Error::invalid_value(
                de::Unexpected::Str(&name),
                &"`agent-<n>`, `shared-<n>`, `job-<n>` or `lease-<n>`",
            ))
        }
    }
}

pub enum Unstarted {
    Uncreated(String),
    Created {
        which: Which,
        id: SandboxId,
        reason: String,
    },
}

impl From<String> for Unstarted {
    fn from(reason: String) -> Self {
        Self::Uncreated(reason)
    }
}

impl Unstarted {
    pub fn reason(&self) -> &str {
        match self {
            Self::Uncreated(reason) | Self::Created { reason, .. } => reason,
        }
    }

    /// Returns the start failure with console evidence. An error also means that deletion
    /// or its record failed, so this instance cannot acknowledge the work teardown.
    pub fn dispose(self, sandboxes: &Sandboxes<'_, impl Host>) -> Result<String, String> {
        match self {
            Self::Uncreated(reason) => Ok(reason),
            Self::Created { which, id, reason } => sandboxes.unstarted(which, &id, &reason),
        }
    }
}

/// A sandbox whose sessions are up, to be deleted through [`Sandboxes::delete`].
pub struct Started<C> {
    which: Which,
    id: SandboxId,
    pub sessions: Sessions<C>,
}

type Asked<'a> = (&'a Name, &'a Image, User, &'a [Asset]);

impl<'p> Published<'p> {
    /// Stops as interrupted before each publish once a signal has come, as one may take minutes.
    pub fn create(
        run: &RunTag,
        providers: &ByProvider<&'p dyn Provider>,
        placed: &'p Placed,
        capable: &Capable<'p>,
        sandboxd: &Path,
        dialer: &'p Dialer,
        record: &record::Active,
    ) -> Result<(Self, Vec<log::AssetPublished>), Stopped> {
        let workflow = placed.workflow();
        let providers = placed.by_provider(|name| {
            let provider = *providers.get(name);
            let meets = match provider.meeting() {
                Meeting::Local(creator) => Meets::Sockets(creator),
                Meeting::Listen(listens) => Meets::Dials(listens, dialer),
                Meeting::Connected(connects) => Meets::Connects(connects),
            };
            let sandboxd = interruption::publish(
                |interrupted| provider.publish_sandboxd(sandboxd, interrupted),
                format_args!("publishing `sandboxd` on provider `{name}` failed"),
            )?;
            Ok::<_, Stopped>(Hosting {
                provider,
                sandboxd,
                meets,
            })
        })?;
        // Before the images, so that a file that isn't as the workflow pins it fails the run
        // before any image is published.
        let (assets, published_assets) = assets::publish(run, placed, &capable.holding)?;
        let mut published: Vec<(Asked<'_>, ImageRef)> = Vec::new();
        let images = workflow.by_role(|(role, _)| {
            let sandbox = workflow.sandbox(role);
            let on = &placed.placement(role).provider;
            let Hosting {
                provider, sandboxd, ..
            } = providers.get(on);
            let assets = match provider.assets() {
                None => &*sandbox.assets,
                Some(_) => &[],
            };
            let (image, user) = (&sandbox.image, sandbox.user);
            let asked = (on, image, user, assets);
            if let Some((_, found)) = published.iter().find(|(held, _)| *held == asked) {
                return Ok(found.clone());
            }
            let image = interruption::publish(
                |interrupted| provider.publish_image(image, user, sandboxd, assets, interrupted),
                format_args!(
                    "publishing role `{}`'s image on provider `{on}` failed",
                    sandbox.name
                ),
            )?;
            published.push((asked, image.clone()));
            Ok::<_, Stopped>(image)
        })?;
        let companions = meets::publish_companions(placed, &providers, &capable.companioned)?;
        let sockets = record.sockets().map_err(|error| error.to_string())?;
        let published = Self {
            providers,
            images,
            assets,
            companions,
            sockets,
        };
        Ok((published, published_assets))
    }
}

impl<'p, H: Host> Sandboxes<'p, H> {
    pub fn new(
        published: Published<'p>,
        run: RunTag,
        placed: &'p Placed,
        record: &'p record::Active,
        logged: Sender<Input<H::Clock>>,
    ) -> Self {
        let Published {
            providers,
            images,
            assets,
            companions,
            sockets,
        } = published;
        // A start ends within a fortieth of its role's startup, or 15 s, and a list's time, of its
        // sandbox's end; so the looks follow the run's quickest startup.
        let between_looks = (placed.workflow().roles())
            .fold(Duration::from_secs(15), |between, (role, _)| {
                between.min(placed.startup(role) / 40)
            });
        Self {
            run,
            placed,
            providers,
            images,
            assets,
            companions,
            sockets,
            record,
            logged,
            inventory: Mutex::default(),
            between_looks,
        }
    }

    /// `by`, its startup bound, and `hard_end` are times on `clock`. On failure the caller owns
    /// disposal, so it can release prepared peers before a console read or deletion. `wrap` makes
    /// what `arrivals` takes of an arrival on the session of the container that it is given. That
    /// is `main`, but in a runner's sandbox.
    pub fn start<T: Send + 'static>(
        &self,
        which: Which,
        ops: Option<OpPayloadLimit>,
        (clock, by): (&H::Clock, Duration),
        hard_end: Duration,
        arrivals: Sender<T>,
        wrap: impl Fn(ContainerId, Arrival) -> T + Clone + Send + 'static,
    ) -> Result<Started<H::Clock>, Unstarted> {
        let name = which.name();
        let unix = |at| UnixTime::of(time::realtime_at(clock, at));
        let hard_end = unix(hard_end)?;
        let role = which.role();
        let workflow = self.placed.workflow();
        let model = workflow.model(role).is_some();
        let placement = self.placed.placement(role);
        let hosting = self.providers.get(&placement.provider);
        let create = Create {
            run: self.run.clone(),
            name,
            role: provider_role(workflow, role, workflow.capacity().instances(role)),
            instance: which.instance(),
            class: placement.class.clone(),
            image: self.images.get(role).clone(),
            assets: self.assets.get(&role).cloned().unwrap_or_default(),
            sandboxd: hosting.sandboxd.clone(),
            ops: ops.is_some(),
            model,
            hard_end,
            by: unix(by)?.min(hard_end),
        };
        let companions = match which {
            Which::Lease(_, runner, _) => self.companions.get(&runner),
            Which::Agent(_) | Which::Shared(_) | Which::Call(..) => None,
        };
        let none = Vec::new();
        let companions = companions.unwrap_or(&none);
        let on = &placement.provider;
        // Recorded before anything of it can exist, so that a reap finds it.
        let known = hosting.meets.known(&create);
        if let Some((id, settled)) = &known {
            self.made(on, id, which, SandboxState::Starting(*settled))?;
        }
        let (id, registrations) = match (self.create(on, &create, companions, clock), known) {
            (Ok(created), _) => created,
            (Err(reason), Some((id, _))) => return Err(Unstarted::Created { which, id, reason }),
            (Err(reason), None) => return Err(reason.into()),
        };
        let recorded = self.made(on, &id, which, SandboxState::Created);
        let sessions = recorded.and_then(|()| {
            let (sandbox, opens) = ((which, &id, hosting.provider), (ops, model));
            self.meet(sandbox, registrations?, (clock, by), opens, arrivals, wrap)
        });
        match sessions {
            Ok(sessions) => Ok(Started {
                which,
                id,
                sessions,
            }),
            Err(reason) => {
                let reason = reason + &self.said(on, &id);
                Err(Unstarted::Created { which, id, reason })
            }
        }
    }

    // Listed before its record is written, as `unstarted` finds it even if the write fails.
    fn made(
        &self,
        on: &'p Name,
        id: &SandboxId,
        which: Which,
        state: SandboxState<'_>,
    ) -> Result<(), String> {
        let made = Made {
            on,
            id: id.clone(),
            which,
            deleted: false,
        };
        let recorded = self.write_sandbox(&made, state);
        let created = &mut stdx::unpoisoned(self.inventory.lock()).created;
        if !created.iter().any(|it| it.on == on && it.id == *id) {
            created.push(made);
        }
        recorded
    }

    fn create(
        &self,
        on: &'p Name,
        create: &Create,
        companions: &Companions<'p>,
        clock: &H::Clock,
    ) -> Result<(SandboxId, Result<Registrations, String>), String> {
        let began = clock.now();
        let meets = self.providers.get(on).meets;
        let tell = |said: &str| {
            self.send([log::Entry::Waits {
                sandbox: create.name.clone(),
                said: said.to_owned(),
            }]);
        };
        let started = meets.create(&self.sockets, create, companions, &tell);
        let (Created { id, phases }, registrations) = started.inspect_err(|_| {
            let mut inventory = stdx::unpoisoned(self.inventory.lock());
            inventory.unnamed.insert(on);
        })?;
        self.send([log::Entry::Created {
            sandbox: create.name.clone(),
            began,
            phases,
            at: clock.now(),
        }]);
        Ok((id, registrations))
    }

    // A list leaves a sandbox out only once it is deleted, or has ended and been freed
    // (`Sweep::list`), so only a list that finds it running says it hasn't ended.
    fn ended(&self, provider: &dyn Provider, id: &SandboxId) -> Result<bool, String> {
        let listed = provider.list(&self.run)?;
        Ok(!(listed.iter()).any(|listed| listed.id == *id && !listed.ended))
    }

    fn waits(&self, on: &Name, id: &SandboxId, said: &str) {
        let made = {
            let inventory = stdx::unpoisoned(self.inventory.lock());
            let mut made = inventory.created.iter();
            made.find(|made| made.on == on && made.id == *id).cloned()
        };
        self.send(made.map(|made| log::Entry::Waits {
            sandbox: made.which.name(),
            said: said.to_owned(),
        }));
    }

    // Deletes a sandbox that didn't start. The message is `error` with the sandbox's console and
    // the failure of the delete or of its record, if any.
    fn unstarted(&self, which: Which, id: &SandboxId, error: &str) -> Result<String, String> {
        let provider = self.provider(which);
        let mut parts = vec![format!("sandbox {}: {error}", id.as_str())];
        match provider.console(&self.run, id) {
            Ok(console) => {
                let text = console.text.trim();
                if !text.is_empty() {
                    parts.push(format!("its console ends: {text}"));
                }
            }
            Err(error) => parts.push(format!("its console can't be read: {error}")),
        }
        let (logged, went, recorded) = self.delete_now(which, id);
        self.send(logged);
        let disposed = went.is_ok() && recorded.is_ok();
        match went {
            Ok(found @ Found::Something(_)) => parts.push(there(self.on(which), &found)),
            Ok(Found::Nothing | Found::Unsaid) => {}
            Err(error) => parts.push(format!("deleting it failed: {error}")),
        }
        parts.extend(recorded.err());
        let reason = parts.join("; ");
        if disposed { Ok(reason) } else { Err(reason) }
    }

    fn said(&self, on: &Name, id: &SandboxId) -> String {
        let said = self.providers.get(on).meets.said(id);
        said.map_or_else(String::new, |said| {
            format!("; provider `{on}` says: {said}")
        })
    }

    pub fn workflow(&self) -> &'p Workflow {
        self.placed.workflow()
    }

    fn on(&self, which: Which) -> &'p Name {
        &self.placed.placement(which.role()).provider
    }

    fn provider(&self, which: Which) -> &'p dyn Provider {
        self.providers.get(self.on(which)).provider
    }

    pub fn delete(&self, started: Started<H::Clock>) -> (Vec<log::Entry>, Result<String, String>) {
        let Started {
            which,
            id,
            sessions,
        } = started;
        let lost = sessions.main.ended().is_some();
        // First, as a sandbox ends with its session, even if its delete takes long, or fails.
        drop(sessions);
        self.delete_one(which, &id, lost)
    }

    pub fn lost(&self, which: Which) -> (Vec<log::Entry>, Result<String, String>) {
        let id = {
            let inventory = stdx::unpoisoned(self.inventory.lock());
            let mut made = inventory.created.iter().rev();
            let made = made.find(|made| made.which.name() == which.name());
            made.map(|made| made.id.clone())
        };
        match id {
            Some(id) => self.delete_one(which, &id, true),
            None => (Vec::new(), Ok(String::new())),
        }
    }

    fn delete_one(
        &self,
        which: Which,
        id: &SandboxId,
        lost: bool,
    ) -> (Vec<log::Entry>, Result<String, String>) {
        let on = self.on(which);
        let done = (stdx::unpoisoned(self.inventory.lock()).created.iter())
            .any(|made| made.on == on && made.id == *id && made.deleted);
        if done {
            return (Vec::new(), Ok(String::new()));
        }
        let mut known = String::new();
        if lost {
            known = self.said(on, id);
        }
        let (logged, went, recorded) = self.delete_now(which, id);
        if lost && let Ok(found @ (Found::Something(_) | Found::Nothing)) = &went {
            known.push_str("; ");
            known.push_str(&there(on, found));
        }
        let done = went.context("deleting the sandbox failed");
        let logged = logged.into_iter().collect();
        (logged, super::failed_also(done.map(|_| known), recorded))
    }

    fn delete_now(
        &self,
        which: Which,
        id: &SandboxId,
    ) -> (
        Option<log::Entry>,
        Result<Found, String>,
        Result<(), String>,
    ) {
        let on = self.on(which);
        let tell = |id: &_, said: &_| self.waits(on, id, said);
        let mut went = Err("its provider didn't say how it went".to_owned());
        let mut each = |_: &_, it| went = it;
        let ids = std::slice::from_ref(id);
        (self.provider(which)).delete(&self.run, ids, &tell, &mut each);
        let (logged, recorded) = self.record_delete(on, id, &went);
        (logged, went, recorded)
    }

    fn write_sandbox(&self, made: &Made<'_>, state: SandboxState<'_>) -> Result<(), String> {
        let Made { on, id, which, .. } = made;
        self.record
            .sandbox(*which, self.workflow())
            .report(on, id, state)
    }

    fn record_delete(
        &self,
        on: &Name,
        id: &SandboxId,
        went: &Result<Found, String>,
    ) -> (Option<log::Entry>, Result<(), String>) {
        let made = {
            let mut inventory = stdx::unpoisoned(self.inventory.lock());
            let mut created = inventory.created.iter_mut();
            let made = created.find(|made| made.on == on && made.id == *id);
            made.map(|made| {
                made.deleted = went.is_ok();
                made.clone()
            })
        };
        let logged = went.as_ref().ok().map(|found| {
            log::Entry::Deleted(Deleted {
                sandbox: made.as_ref().map(|made| made.which.name()),
                provider: on.clone(),
                id: id.clone(),
                found: found.clone(),
            })
        });
        let state = (went.as_ref()).map_or(SandboxState::Undeleted, SandboxState::Deleted);
        let written = made.map(|made| self.write_sandbox(&made, state));
        (logged, written.unwrap_or(Ok(())))
    }

    fn send(&self, logged: impl IntoIterator<Item = log::Entry>) {
        for entry in logged {
            // The loop's inbox outlives every thread that starts or deletes a sandbox.
            let _ = self.logged.send(Input::Logged(entry));
        }
    }

    /// After work drains, sweeps providers whose failed creates could have allocated an instance.
    /// A provider can list such an instance only later. It never received a work command.
    pub fn finish_work(&self) -> Result<(), String> {
        let unnamed = std::mem::take(&mut stdx::unpoisoned(self.inventory.lock()).unnamed);
        if unnamed.is_empty() {
            return Ok(());
        }
        self.sweep_on(|name| unnamed.contains(name))
    }

    /// Deletes what each provider still lists of the run, so that a run ends with none of its
    /// sandboxes left, and records each delete.
    pub fn sweep(&self) -> Result<(), String> {
        self.sweep_on(|_| true)
    }

    fn sweep_on(&self, include: impl Fn(&Name) -> bool) -> Result<(), String> {
        let providers =
            self.providers
                .iter()
                .filter(|(name, _)| include(name))
                .map(|(name, hosting)| {
                    let provider: &dyn Sweep = hosting.provider;
                    (name, provider)
                });
        let record = |name: &Name, id: &SandboxId, went: &Result<Found, String>| {
            let (logged, recorded) = self.record_delete(name, id, went);
            self.send(logged);
            recorded
        };
        let remaining: Vec<_> = stdx::unpoisoned(self.inventory.lock())
            .created
            .iter()
            .filter(|made| !made.deleted)
            .map(|made| (made.on.clone(), made.id.clone()))
            .collect();
        let tell = |on: &_, id: &_, said: &_| self.waits(on, id, said);
        sweep(providers, &self.run, &remaining, record, &tell).result
    }
}

fn there(on: &Name, found: &Found) -> String {
    let state = match found {
        Found::Something(state) => format!("its sandbox as {state}"),
        Found::Nothing | Found::Unsaid => "nothing of its sandbox".to_owned(),
    };
    format!("provider `{on}` then found {state}")
}

pub struct Deleted {
    pub sandbox: Option<Name>,
    pub provider: Name,
    pub id: SandboxId,
    pub found: Found,
}

pub struct SweepReport {
    /// Only providers whose list, deletes and receipts all succeeded.
    pub listed: Vec<(Name, Vec<SandboxId>)>,
    pub ended: Vec<(Name, SandboxId, Found)>,
    pub result: Result<(), String>,
}

pub fn sweep<'p>(
    providers: impl IntoIterator<Item = (&'p Name, &'p dyn Sweep)>,
    run: &RunTag,
    known: &[(Name, SandboxId)],
    after: impl Fn(&Name, &SandboxId, &Result<Found, String>) -> Result<(), String>,
    tell: &(dyn Fn(&Name, &SandboxId, &str) + Sync),
) -> SweepReport {
    let mut listed = Vec::new();
    let mut ended = Vec::new();
    let mut failures = Vec::new();
    for (name, provider) in providers {
        let list = provider.list(run).context(format_args!(
            "listing the run's sandboxes on provider `{name}` failed"
        ));
        let (ids, unread) = match list {
            Ok(entries) => (entries.into_iter().map(|entry| entry.id).collect(), None),
            Err(why) => (Vec::new(), Some(why)),
        };
        // Delete checks ownership independently, even when the provider cannot list.
        let missing = known
            .iter()
            .filter_map(|(on, id)| (on == name && !ids.contains(id)).then_some(id));
        let deleting: Vec<_> = ids.iter().chain(missing).cloned().collect();
        let (mut unlisted, mut unrecorded) = (Vec::new(), Vec::new());
        let mut undeleted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut each = |id: &SandboxId, went: Result<Found, String>| {
            // A v1 record with no outstanding IDs can be pruned. Keep the IDs until a list
            // succeeds, even if that means asking for the same idempotent deletion again.
            if unread.is_none() {
                unrecorded.extend(after(name, id, &went).err());
            }
            match went {
                Ok(_) if ids.contains(id) => {}
                Ok(found) => unlisted.push((name.clone(), id.clone(), found)),
                Err(why) => undeleted
                    .entry(why)
                    .or_default()
                    .push(id.as_str().to_owned()),
            }
        };
        if !deleting.is_empty() {
            provider.delete(run, &deleting, &|id, said| tell(name, id, said), &mut each);
        }
        let undeleted = undeleted.iter().map(|(why, ids)| {
            let ids = ids.join(", ");
            format!("deleting what the run left on provider `{name}` failed: {ids}: {why}")
        });
        let failed = unread.into_iter().chain(undeleted).chain(unrecorded);
        let failed: Vec<String> = failed.collect();
        if failed.is_empty() {
            ended.extend(unlisted);
            listed.push((name.clone(), ids));
        }
        failures.extend(failed);
    }
    let result = if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    };
    SweepReport {
        listed,
        ended,
        result,
    }
}

/// Looks at whether a sandbox has ended, at most once per `between` by the run's clock, and keeps
/// the failure of the last look if no look has succeeded since.
struct Looks<'c, C> {
    clock: &'c C,
    last: Cell<Duration>,
    ended: Cell<bool>,
    failed: RefCell<Option<String>>,
}

impl<'c, C: Clock> Looks<'c, C> {
    fn new(clock: &'c C) -> Self {
        Self {
            clock,
            last: Cell::new(clock.now()),
            ended: Cell::new(false),
            failed: RefCell::new(None),
        }
    }

    // The first look comes `between` after the create returned, so every list speaks for the
    // sandbox it made.
    fn ended(&self, between: Duration, look: impl FnOnce() -> Result<bool, String>) -> bool {
        let since = self.clock.now().saturating_sub(self.last.get());
        if !self.ended.get() && since >= between {
            match look() {
                Ok(ended) => {
                    self.failed.replace(None);
                    self.ended.set(ended);
                }
                Err(error) => {
                    self.failed.replace(Some(error));
                }
            }
            self.last.set(self.clock.now());
        }
        self.ended.get()
    }

    fn found(&self) -> (bool, Option<String>) {
        (self.ended.get(), self.failed.take())
    }
}

/// How a sandbox runs `command`: with no standard input, and its output written into the
/// sandbox's `.pumpkin` directory.
pub fn launch(command: &Command) -> Launch {
    let Command { argv, env, cwd } = command;
    Launch {
        argv: argv.clone(),
        env: command_env(env),
        cwd: cwd.clone(),
        stdin: None,
        stdout: pumpkin_dir().join(&command_stdout()),
        stderr: pumpkin_dir().join(&command_stderr()),
    }
}
