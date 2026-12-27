//! [`Workflow::parse`] checks the IR and resolves references to typed IDs. Each ID is valid
//! only in the workflow that issued it.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ir::{
    self, AbsolutePath, Asset, Command, Companion, CpuFlag, CpuModel, Dir, Env, File, Gpu, Image,
    JsonPointer, ModelRoute, Name, TargetLifetime, User,
};
use crate::sandbox::MAX_OP_PAYLOAD_BYTES;

pub mod body;
mod capacity;
mod errors;
mod ops;
mod parse;

pub use capacity::Capacity;
pub use errors::{At, ParseError, ParseErrors, Part};

/// The most seconds that a run's deadline, longest finalize grace and final timeout may add up to.
///
/// A run's hard end adds its sandboxes' startups, each at most `MAX_STARTUP_SECONDS`, so every
/// time derived from it fits the providers' timers and the log's times.
pub const MAX_RUN_SECONDS: u64 = 30 * 24 * 60 * 60;

/// A workflow that parsing checked: only parsing makes one, so code past it needn't check again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workflow {
    ir: crate::ir::Workflow,
    /// Each role's sandbox, by its id.
    roles: Vec<Sandbox>,
    agents: BTreeMap<AgentId, Agent>,
    targets: BTreeMap<RoleId, Target>,
    runners: BTreeMap<RoleId, Runner>,
    job_functions: Vec<JobFunction>,
    sessions: Vec<Session>,
    final_call: Final,
    capacity: Capacity,
}

impl Workflow {
    pub fn ir(&self) -> &crate::ir::Workflow {
        &self.ir
    }

    /// Each agent in the IR's role order.
    pub fn agents(&self) -> impl ExactSizeIterator<Item = &Agent> {
        self.agents.values()
    }

    pub fn agent_by_id(&self, id: AgentId) -> &Agent {
        &self.agents[&id]
    }

    pub fn work_deadline(&self) -> Duration {
        Duration::from_secs(self.ir.deadline_seconds.get())
    }

    pub fn target(&self, id: TargetId) -> &Target {
        &self.targets[&id.0]
    }

    /// Targets whose sandbox spans the work phase, in declaration order.
    pub fn work_targets(&self) -> impl Iterator<Item = TargetId> {
        self.targets.iter().filter_map(|(role, target)| {
            (target.lifetime == TargetLifetime::WorkPhase).then_some(TargetId(*role))
        })
    }

    pub fn runner(&self, id: RunnerId) -> &Runner {
        &self.runners[&id.0]
    }

    pub fn sandbox(&self, role: RoleId) -> &Sandbox {
        &self.roles[role.0]
    }

    /// The model route of `role`, the agent's or a target's, with the budgets of its entries, if
    /// it has one.
    pub fn model(&self, role: RoleId) -> Option<&ModelRoute> {
        if let Some(agent) = self.agents.get(&AgentId(role)) {
            return agent.model.as_ref();
        }
        let target = self.targets.get(&role).map(|target| &target.model);
        target.and_then(Option::as_ref)
    }

    /// Returns zero for agents and targets.
    pub fn companions(&self, role: RoleId) -> usize {
        self.runners
            .get(&role)
            .map_or(0, |runner| runner.companions.len())
    }

    /// Each role, by its id, and its sandbox, in the IR's order.
    pub fn roles(&self) -> impl Iterator<Item = (RoleId, &Sandbox)> {
        self.indexed_roles()
    }

    fn indexed_roles(&self) -> impl ExactSizeIterator<Item = (RoleId, &Sandbox)> {
        (self.roles.iter().enumerate()).map(|(index, sandbox)| (RoleId(index), sandbox))
    }

    /// What `f` makes of each role, by its id, and its sandbox, in [`roles`](Self::roles)' order.
    /// Fails with `f`'s first error, calling `f` on no role after it.
    pub fn by_role<T, E>(
        &self,
        f: impl FnMut((RoleId, &Sandbox)) -> Result<T, E>,
    ) -> Result<ByRole<T>, E> {
        self.indexed_roles()
            .map(f)
            .collect::<Result<_, _>>()
            .map(ByRole)
    }

    /// Checks every role in declaration order, returning all errors or one value per role.
    pub fn check_roles<T>(
        &self,
        mut check: impl FnMut((RoleId, &Sandbox)) -> Result<T, Box<ParseError>>,
    ) -> Result<ByRole<T>, ParseErrors> {
        let roles = self.indexed_roles();
        let mut values = Vec::with_capacity(roles.len());
        let mut errors = Vec::new();
        for role in roles {
            match check(role) {
                Ok(value) => values.push(value),
                Err(error) => errors.push(*error),
            }
        }
        ParseErrors::check(errors)?;
        Ok(ByRole(values))
    }

    /// Each agent's job functions, in the IR's order.
    pub fn job_functions(&self) -> impl Iterator<Item = (JobFunctionId, &JobFunction)> {
        let functions = self.job_functions.iter().enumerate();
        functions.map(|(index, function)| (JobFunctionId(index), function))
    }

    pub fn job_functions_of(
        &self,
        role: RoleId,
    ) -> impl Iterator<Item = (JobFunctionId, &JobFunction)> {
        self.job_functions()
            .filter(move |(_, function)| function.holder.role() == role)
    }

    pub fn job_function(&self, id: JobFunctionId) -> &JobFunction {
        &self.job_functions[id.0]
    }

    /// Every role's sessions: each agent's, then each target's, each in the IR's order.
    pub fn sessions(&self) -> impl Iterator<Item = (SessionId, &Session)> {
        (self.sessions.iter().enumerate()).map(|(index, grant)| (SessionId(index), grant))
    }

    pub fn session(&self, id: SessionId) -> &Session {
        &self.sessions[id.0]
    }

    fn agent_grants(&self, role: RoleId) -> &[ir::Grant] {
        match &self.ir.roles[role.0].runtime {
            ir::Runtime::Agent(agent) => &agent.grants,
            ir::Runtime::Target(_) | ir::Runtime::Runner(_) => &[],
        }
    }

    pub fn output_grants(&self, role: RoleId) -> impl Iterator<Item = OutputGrant<'_>> {
        self.agent_grants(role)
            .iter()
            .filter_map(|grant| match grant.function {
                ir::Function::Output(mode) => Some(OutputGrant {
                    name: &grant.name,
                    help: &grant.help,
                    mode,
                }),
                ir::Function::Job(_) | ir::Function::Session(_) => None,
            })
    }

    /// The gateway bounds the whole session before the core checks each grant's own limit.
    pub fn op_payload_limit(&self, agent: AgentId) -> OpPayloadLimit {
        self.agent_grants(agent.role())
            .iter()
            .map(|grant| match &grant.function {
                ir::Function::Job(job) => OpPayloadLimit(job.payload_max_bytes.get()),
                ir::Function::Output(mode) => self.final_call.output_limit(*mode),
                ir::Function::Session(_) => OpPayloadLimit::NONE,
            })
            .max()
            .unwrap_or(OpPayloadLimit::NONE)
    }

    /// The call that receives the outputs and returns the run's result.
    pub fn final_call(&self) -> &Final {
        &self.final_call
    }

    pub fn capacity(&self) -> &Capacity {
        &self.capacity
    }
}

/// A class of sandbox that a provider creates, such as a size of machine, and what a run may
/// rely on of its sandboxes, which a role is placed in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Class {
    pub offers: Offers,
    /// The most seconds a sandbox's start takes, from the start of its create until its
    /// `sandboxd` has met the gateway and its session is set up.
    pub startup_seconds: StartupSeconds,
    /// What a sandbox of the class costs an hour, as the operator's settings give it, if they do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usd_per_hour: Option<UsdPerHour>,
}

/// The most seconds that a sandbox's start may take: a day.
const MAX_STARTUP_SECONDS: u64 = 24 * 60 * 60;

/// In whole seconds.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
#[serde(try_from = "u64", into = "u64")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct StartupSeconds(NonZeroU64);

impl StartupSeconds {
    /// `seconds`, if it is from 1 to `MAX_STARTUP_SECONDS`.
    pub const fn new(seconds: u64) -> Option<Self> {
        match NonZeroU64::new(seconds) {
            Some(seconds) if seconds.get() <= MAX_STARTUP_SECONDS => Some(Self(seconds)),
            _ => None,
        }
    }

    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl TryFrom<u64> for StartupSeconds {
    type Error = String;

    fn try_from(seconds: u64) -> Result<Self, Self::Error> {
        Self::new(seconds).ok_or_else(|| {
            format!(
                "`startup_seconds` is {seconds}: give 1 to {MAX_STARTUP_SECONDS}, a day, the most \
                 that a sandbox's start may take"
            )
        })
    }
}

impl From<StartupSeconds> for u64 {
    fn from(seconds: StartupSeconds) -> Self {
        seconds.get()
    }
}

const MAX_USD_PER_HOUR: f64 = 1e6;

/// A price in US dollars an hour, to the millionth of a dollar, such as `0.3672`: what an
/// operator says a sandbox costs, which a run's record keeps beside the time it ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct UsdPerHour {
    micros: u64,
}

impl TryFrom<f64> for UsdPerHour {
    type Error = String;

    fn try_from(usd: f64) -> Result<Self, Self::Error> {
        if !(0.0..=MAX_USD_PER_HOUR).contains(&usd) {
            return Err(format!(
                "{usd} is not a price in dollars an hour: give one from 0 to {MAX_USD_PER_HOUR}, \
                 such as 0.3672"
            ));
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "from 0 to 10^12, as just checked"
        )]
        let micros = (usd * 1e6).round() as u64;
        Ok(Self { micros })
    }
}

impl From<UsdPerHour> for f64 {
    fn from(price: UsdPerHour) -> Self {
        #[expect(clippy::cast_precision_loss, reason = "at most 10^12, below 2^53")]
        let micros = price.micros as Self;
        micros / 1e6
    }
}

/// The resources and features a provider offers per sandbox of this class.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Offers {
    /// In thousandths of a CPU.
    pub cpu_millis: NonZeroU64,
    pub memory_bytes: NonZeroU64,
    /// None if its sandboxes have no GPU.
    pub gpu: Option<Gpu>,
    pub cpu_features: BTreeSet<CpuFlag>,
    /// None if the provider states no model.
    pub cpu_model: Option<CpuModel>,
    /// Whether each sandbox holds a runner's companions beside its own container
    /// ([`ir::RunnerRuntime::companions`](crate::ir::RunnerRuntime::companions)).
    pub companions: bool,
    /// Whether each sandbox holds a role's assets ([`ir::Role::assets`](crate::ir::Role::assets)).
    pub assets: bool,
}

/// A role of any kind, by its place among the IR's roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleId(usize);

impl RoleId {
    /// The role's index in the workflow's IR declaration order.
    pub fn index(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(RoleId);

impl AgentId {
    pub fn role(self) -> RoleId {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetId(RoleId);

impl TargetId {
    pub fn role(self) -> RoleId {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunnerId(RoleId);

impl RunnerId {
    pub fn role(self) -> RoleId {
        self.0
    }
}

/// A value for each role of the workflow that made it, by the role's id
/// ([`Workflow::by_role`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ByRole<T>(Vec<T>);

impl<T> ByRole<T> {
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.0.iter()
    }

    /// The value for `role`, a role of the workflow that made this.
    pub fn get(&self, role: RoleId) -> &T {
        &self.0[role.0]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobFunctionId(usize);

/// What a job runs: a call of one of the agent's job functions, or the workflow's [`Final`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobOf {
    Function(JobFunctionId),
    Final,
}

pub type Needs = crate::ir::Needs<MemoryBytes>;

impl TryFrom<&crate::ir::Needs> for Needs {
    type Error = String;

    fn try_from(needs: &crate::ir::Needs) -> Result<Self, String> {
        let crate::ir::Needs {
            cpu_millis,
            memory_bytes,
            gpu,
            cpu_features,
            cpu_model,
        } = needs;
        Ok(Self {
            cpu_millis: *cpu_millis,
            memory_bytes: MemoryBytes::try_from(*memory_bytes)?,
            gpu: gpu.clone(),
            cpu_features: cpu_features.clone(),
            cpu_model: cpu_model.clone(),
        })
    }
}

pub type Resources = crate::ir::Resources<MemoryBytes>;

impl From<Resources> for crate::ir::Resources {
    fn from(resources: Resources) -> Self {
        let Resources {
            cpu_millis,
            memory_bytes,
        } = resources;
        Self {
            cpu_millis,
            memory_bytes: memory_bytes.0,
        }
    }
}

/// A positive multiple of one MiB, stored in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "NonZeroU64")]
pub struct MemoryBytes(NonZeroU64);

impl MemoryBytes {
    pub const PER_MIB: u64 = 1 << 20;

    /// Rounds down to whole MiB. Returns `None` below one MiB.
    pub fn floor(bytes: NonZeroU64) -> Option<Self> {
        NonZeroU64::new(bytes.get() - bytes.get() % Self::PER_MIB).map(Self)
    }

    pub fn get(self) -> u64 {
        self.0.get()
    }

    pub fn mib(self) -> u64 {
        self.get() / Self::PER_MIB
    }
}

impl From<MemoryBytes> for NonZeroU64 {
    fn from(bytes: MemoryBytes) -> Self {
        bytes.0
    }
}

impl TryFrom<NonZeroU64> for MemoryBytes {
    type Error = String;

    fn try_from(bytes: NonZeroU64) -> Result<Self, String> {
        if bytes.get().is_multiple_of(Self::PER_MIB) {
            return Ok(Self(bytes));
        }
        Err(format!(
            "`memory_bytes` is {bytes}: give a whole number of MiB (a multiple of {} bytes)",
            Self::PER_MIB
        ))
    }
}

/// What every role has: the sandbox its instances run in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sandbox {
    pub name: Name,
    pub image: Image,
    /// See [`ir::Role::assets`](crate::ir::Role::assets), whose rules they keep.
    pub assets: Vec<Asset>,
    pub user: User,
    pub needs: Needs,
    /// The role's place in the IR, where placing it reports what is wrong.
    at: JsonPointer,
}

impl Sandbox {
    /// The role's place in the IR, such as `/roles/1`.
    pub fn at(&self) -> &JsonPointer {
        &self.at
    }
}

/// The agent role; see [`ir::AgentRuntime`], whose rules its `dirs`
/// and `files` keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: AgentId,
    pub command: Command,
    /// In order of their paths.
    pub dirs: Vec<Dir>,
    pub files: Vec<File>,
    pub stdin: Option<String>,
    /// See
    /// [`ir::AgentRuntime::finalize_grace_seconds`](crate::ir::AgentRuntime::finalize_grace_seconds).
    pub finalize_grace: Duration,
    /// The agent's model route, with the budgets of its entries, if it has one.
    pub model: Option<ModelRoute>,
}

/// A target role; see [`ir::TargetRuntime`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub lifetime: TargetLifetime,
    pub cwd: AbsolutePath,
    pub env: Env,
    /// The target's model route, with the budgets of its entries, if it has one.
    pub model: Option<ModelRoute>,
}

/// A runner role; see [`ir::RunnerRuntime`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runner {
    pub cwd: AbsolutePath,
    pub env: Env,
    /// Each named once among them, as parsing checks.
    companions: Vec<Companion>,
}

impl Runner {
    /// Each of its companions, by its id, in the order declared.
    pub fn companions(&self) -> impl ExactSizeIterator<Item = (CompanionId, &Companion)> {
        let companions = self.companions.iter().enumerate();
        companions.map(|(index, companion)| (CompanionId(index), companion))
    }

    /// Its companion `id`, one of its own.
    pub fn companion(&self, id: CompanionId) -> &Companion {
        &self.companions[id.0]
    }
}

/// One of a runner's companions, by its place among those that the runner declares. It is valid
/// only for the runner that issued it ([`Runner::companions`]).
// A typed index into what its runner declares, as rust-analyzer's `la_arena::Idx` is into its
// arena:
// https://github.com/rust-lang/rust-analyzer/blob/b74e96f509baf0be70281c55f14cb18fefbc6b22/lib/la-arena/src/lib.rs#L44-L48
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompanionId(usize);

impl CompanionId {
    /// The companion's index in its runner's declaration order.
    pub fn index(self) -> usize {
        self.0
    }
}

/// One of the containers of a runner's sandboxes, which an op names by its
/// [`Container`](crate::ir::Container): `main`, or one of the runner's companions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerId {
    Main,
    Companion(CompanionId),
}

/// A job function of the agent's; see [`ir::JobFunction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobFunction {
    pub help: String,
    pub holder: AgentId,
    pub name: Name,
    /// The target that each call starts afresh.
    pub target: TargetId,
    pub body: crate::ir::Body,
    pub keywords: serde_json::Map<String, serde_json::Value>,
    /// At most [`MAX_OP_PAYLOAD_BYTES`](crate::sandbox::MAX_OP_PAYLOAD_BYTES), as parsing checks.
    payload_max_bytes: NonZeroU64,
    pub calls: Option<NonZeroU64>,
    pub cumulative_seconds: Option<NonZeroU64>,
    pub call_timeout_seconds: NonZeroU64,
}

impl JobFunction {
    /// [`ir::JobFunction::cumulative_seconds`](crate::ir::JobFunction::cumulative_seconds), as a
    /// [`Duration`].
    pub fn cumulative(&self) -> Option<Duration> {
        self.cumulative_seconds
            .map(|seconds| Duration::from_secs(seconds.get()))
    }

    /// [`ir::JobFunction::call_timeout_seconds`](crate::ir::JobFunction::call_timeout_seconds),
    /// as a [`Duration`].
    pub fn call_timeout(&self) -> Duration {
        Duration::from_secs(self.call_timeout_seconds.get())
    }

    pub fn payload_max_bytes(&self) -> NonZeroU64 {
        self.payload_max_bytes
    }
}

/// A session; see [`ir::Session`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub help: String,
    pub name: Name,
    pub holder: Holder,
    /// An agent's runner has an image no target has
    /// ([`ir::Session::runner`](crate::ir::Session::runner)).
    pub runner: RunnerId,
    pub instances: NonZeroU32,
    pub instance_seconds: NonZeroU64,
    pub cumulative_seconds: Option<NonZeroU64>,
    pub commands: Option<NonZeroU64>,
    pub transfer_bytes: NonZeroU64,
}

/// The role that holds a [`Session`]: the agent, or a target, each of whose calls uses it afresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Agent(AgentId),
    Target(TargetId),
}

impl Holder {
    pub fn role(self) -> RoleId {
        match self {
            Self::Agent(agent) => agent.role(),
            Self::Target(target) => target.role(),
        }
    }
}

impl Session {
    /// [`ir::Session::instance_seconds`](crate::ir::Session::instance_seconds), as a
    /// [`Duration`].
    pub fn instance(&self) -> Duration {
        Duration::from_secs(self.instance_seconds.get())
    }

    /// [`ir::Session::cumulative_seconds`](crate::ir::Session::cumulative_seconds), as a
    /// [`Duration`].
    pub fn cumulative(&self) -> Option<Duration> {
        (self.cumulative_seconds).map(|seconds| Duration::from_secs(seconds.get()))
    }
}

pub struct OutputGrant<'a> {
    pub name: &'a Name,
    pub help: &'a str,
    pub mode: ir::OutputMode,
}

/// The parsed [`ir::Final`]: a body on a target that no job function names,
/// whose `payload_max_bytes` caps every output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Final {
    pub target: TargetId,
    pub body: crate::ir::FinalBody,
    pub keywords: serde_json::Map<String, serde_json::Value>,
    /// At most [`MAX_OP_PAYLOAD_BYTES`](crate::sandbox::MAX_OP_PAYLOAD_BYTES), as parsing checks.
    payload_max_bytes: NonZeroU64,
    /// See [`ir::Final::timeout_seconds`](crate::ir::Final::timeout_seconds).
    pub timeout: Duration,
}

impl Final {
    /// The most bytes a call of an output grant in `mode` may carry.
    pub fn output_limit(&self, mode: ir::OutputMode) -> OpPayloadLimit {
        match mode {
            ir::OutputMode::Submit | ir::OutputMode::Save => {
                OpPayloadLimit(self.payload_max_bytes.get())
            }
            ir::OutputMode::Finish => OpPayloadLimit::NONE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OpPayloadLimit(u64);

impl OpPayloadLimit {
    pub const NONE: Self = Self(0);

    pub fn bytes(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for OpPayloadLimit {
    type Error = String;

    fn try_from(bytes: u64) -> Result<Self, Self::Error> {
        if bytes > MAX_OP_PAYLOAD_BYTES {
            return Err(format!(
                "the op payload limit is {bytes} bytes, over the protocol's \
                 {MAX_OP_PAYLOAD_BYTES}: give at most that"
            ));
        }
        Ok(Self(bytes))
    }
}
