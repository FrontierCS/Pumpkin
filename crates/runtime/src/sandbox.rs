use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;

use decision::{JobId, LeaseId};
use placement::{ByProvider, Placed};
use provider::{
    Create, Created, ImageRef, Phase, Reservation, Role, RunTag, SandboxId, SandboxdRef, UnixTime,
    operation,
};
use schema::ir::{Command, Image, Name};
use schema::sandbox::tree::Limits;
use schema::sandbox::{
    Launch, PUMPKIN_BYTES, command_env, command_stderr, command_stdout, pumpkin_dir,
};
use schema::workflow::{AgentId, ByRole, RoleId, RunnerId, TargetId, Workflow};
use serde::{Deserialize, Deserializer, de};
use stdx::Context as _;

use crate::record::claim::{Claim, Launch as Intent, Ownership};

pub(crate) mod assets;
#[cfg(all(target_os = "linux", feature = "live"))]
mod live;
pub(crate) mod sweep;
pub(crate) mod tunnel;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use live::*;

pub(crate) type Plans<'p> = BTreeMap<RoleId, Plan<'p>>;

pub(crate) enum Plan<'p> {
    Local(Box<dyn operation::Plan<'p> + 'p>),
    Remote(Box<dyn Remote<'p> + 'p>),
}

pub(crate) trait Remote<'p>: operation::Operations<'p> {
    fn launch(
        &self,
        which: Which,
        request: &Create,
        time: operation::Time,
    ) -> Result<operation::Pending<'p, Created>, String>;
}

impl<'p> Plan<'p> {
    pub(crate) fn operations(&self) -> &dyn operation::Operations<'p> {
        match self {
            Self::Local(plan) => plan.as_ref(),
            Self::Remote(plan) => plan.as_ref(),
        }
    }
}

// A live driver knows about proven non-dispatch even if syncing a removal
// fails. A new driver must instead reconstruct ownership from the record.
#[derive(Default)]
pub(crate) struct Launches(BTreeMap<Name, (Which, Intent)>);

impl Launches {
    pub(crate) fn issue(
        &mut self,
        which: Which,
        placed: &Placed,
        write: impl FnOnce(&Intent) -> Result<(), String>,
    ) -> Result<(), String> {
        let name = which.name();
        let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(name.clone()) else {
            return Err(format!("a launch of {name} is already in progress"));
        };
        let launch = Intent {
            name,
            provider: placed.placement(which.role()).provider.clone(),
            slot: which.record_dir(placed.workflow()),
        };
        write(&launch)?;
        entry.insert((which, launch));
        Ok(())
    }

    pub(crate) fn checkpoint(
        &mut self,
        which: Which,
        placed: &Placed,
        claim: &mut Option<Claim>,
        at: provider::Checkpoint<'_>,
        write: impl FnOnce(&str, Option<&Claim>, Option<&Claim>) -> Result<(), String>,
    ) -> Result<(), String> {
        let provider = &placed.placement(which.role()).provider;
        let slot = which.record_dir(placed.workflow());
        Claim::checkpoint(claim, provider, &slot, at, |next, previous| {
            if next.is_none() {
                self.0.remove(&which.name());
            }
            write(&slot, next, previous)
        })
    }

    pub(crate) fn assigned(&mut self, which: Which) {
        self.0.remove(&which.name());
    }

    pub(crate) fn located(&mut self, claim: &Claim) -> Option<Which> {
        self.0
            .extract_if(.., |_, (_, launch)| {
                Some(launch.slot.as_str()) == claim.slot()
            })
            .next()
            .map(|(_, (which, _))| which)
    }

    pub(crate) fn outstanding(&self) -> impl Iterator<Item = Ownership> {
        self.0
            .values()
            .map(|(_, launch)| Ownership::Launch(launch.clone()))
    }
}

pub(crate) fn images(
    placed: &Placed,
    signal: impl Fn() -> Option<crate::Signal>,
    mut publish: impl FnMut(
        &Name,
        &Image,
        &dyn Fn() -> bool,
    ) -> Result<ImageRef, provider::PublishError>,
) -> Result<ByRole<ImageRef>, crate::Stopped> {
    use std::collections::btree_map::Entry;

    let mut published = BTreeMap::new();
    placed.workflow().by_role(|(role, sandbox)| {
        let on = &placed.placement(role).provider;
        let image = &placed.workflow().sandbox(role).image;
        let reference = match published.entry((on, image)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(crate::interruption::publish_with(
                &signal,
                |interrupted| publish(on, image, interrupted),
                format_args!(
                    "publishing role `{}`'s image on provider `{on}` failed",
                    sandbox.name
                ),
            )?),
        };
        Ok(reference.clone())
    })
}

pub(crate) enum Creation<T> {
    Failed(String),
    Assigned {
        id: SandboxId,
        connection: Result<T, String>,
    },
}

pub(crate) fn created<T>(
    claim: Option<&Claim>,
    result: Result<(Created, T), String>,
    report: impl FnOnce(Vec<Phase>),
    record: impl FnOnce(&SandboxId) -> Result<(), String>,
) -> Result<Creation<T>, String> {
    match result {
        Ok((Created { id, phases }, connection)) => {
            let Some(claim) = claim.filter(|claim| claim.id == id) else {
                return Err("provider returned an unclaimed sandbox".into());
            };
            report(phases);
            if !claim.confirmed() {
                record(&id)?;
            }
            Ok(Creation::Assigned {
                id,
                connection: Ok(connection),
            })
        }
        Err(reason) => {
            if claim.is_some_and(Claim::allocated) {
                report(Vec::new());
            }
            let Some(claim) = claim.filter(|claim| claim.confirmed()) else {
                return Ok(Creation::Failed(reason));
            };
            // Retry a failed ID write before removing the provider's last link to it.
            record(&claim.id).map_err(|why| format!("{reason}; {why}"))?;
            Ok(Creation::Assigned {
                id: claim.id.clone(),
                connection: Err(reason),
            })
        }
    }
}

/// The most entries, files and directories, that the host collects from a sandbox in one tree.
pub(super) const ENTRIES: u64 = 100_000;

// What a sandbox's `/pumpkin` holds at most: anything collected from below it fits.
pub(crate) const PUMPKIN: Limits = Limits {
    bytes: PUMPKIN_BYTES,
    entries: ENTRIES,
};

/// Each phase's roles on `provider`, as the provider reserves them.
pub(crate) fn phases(placed: &Placed, provider: &Name) -> Vec<Vec<Role>> {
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

pub(crate) fn reserve(
    placed: &Placed,
    mut acquire: impl FnMut(&Name, &[Vec<Role>]) -> Result<Reservation, String>,
) -> Result<ByProvider<Reservation>, String> {
    placed.by_provider(|name| {
        acquire(name, &phases(placed, name)).context(format_args!("reserving on provider `{name}`"))
    })
}

pub(crate) fn provider_role(workflow: &Workflow, role: RoleId, instances: NonZeroU32) -> Role {
    let sandbox = workflow.sandbox(role);
    Role {
        name: sandbox.name.clone(),
        user: sandbox.user,
        resources: sandbox.needs.resources(),
        instances,
        companions: workflow.companions(role),
    }
}

/// Whose sandbox: the agent's, a `work_phase` target's, a call's target, or an instance of a
/// lease's runner.
#[derive(Clone, Copy)]
pub(super) enum Which {
    Agent(AgentId),
    Shared(TargetId),
    Call(JobId, TargetId, u32),
    Lease(LeaseId, RunnerId, u32),
}

impl Which {
    // One provider resource holds a contiguous group of sockets, main first.
    pub(crate) fn members(self, main: u64, workflow: &Workflow) -> std::ops::Range<u64> {
        main..main + 1 + workflow.companions(self.role()) as u64
    }

    pub(super) fn request(
        self,
        run: &RunTag,
        placed: &Placed,
        image: ImageRef,
        sandboxd: SandboxdRef,
        ops: bool,
        (by, hard_end): (UnixTime, UnixTime),
    ) -> Create {
        let role = self.role();
        let workflow = placed.workflow();
        Create {
            run: run.clone(),
            name: self.name(),
            role: provider_role(workflow, role, workflow.capacity().instances(role)),
            instance: self.instance(),
            class: placed.placement(role).class.clone(),
            image,
            assets: Vec::new(),
            sandboxd,
            ops,
            model: workflow.model(role).is_some(),
            hard_end,
            by: by.min(hard_end),
        }
    }

    pub(super) fn role(self) -> RoleId {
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

    pub(super) fn record_dir(self, workflow: &Workflow) -> String {
        match self {
            Self::Agent(agent) => {
                format!("agents/{}", workflow.sandbox(agent.role()).name)
            }
            Self::Shared(target) => format!("shared/{}", workflow.sandbox(target.role()).name),
            Self::Call(job, ..) => format!("jobs/{}", job.0),
            Self::Lease(lease, ..) => format!("leases/{}", lease.0),
        }
    }

    /// The sandbox's name, unique within its run.
    pub(super) fn name(self) -> Name {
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
pub(super) enum SandboxName {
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

pub(super) struct Deleted {
    pub(super) sandbox: Option<Name>,
    pub(super) provider: Name,
    pub(super) id: SandboxId,
}

/// How a sandbox runs `command`: with no standard input, and its output written into the
/// sandbox's `.pumpkin` directory.
pub(super) fn launch(command: &Command) -> Launch {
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

pub(crate) fn startup_error(
    id: &SandboxId,
    error: &str,
    console: Result<provider::Console, String>,
) -> String {
    let mut parts = vec![format!("sandbox {}: {error}", id.as_str())];
    match console {
        Ok(console) => {
            let text = console.text.trim();
            if !text.is_empty() {
                parts.push(format!("its console ends: {text}"));
            }
        }
        Err(error) => parts.push(format!("its console can't be read: {error}")),
    }
    parts.join("; ")
}
