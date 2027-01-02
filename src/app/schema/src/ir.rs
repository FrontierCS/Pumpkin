//! The workflow IR: the JSON form of a workflow.
//!
//! A workflow is data: [`Role`]s (the agents, the targets their calls start, and the runners that
//! sessions lease), the [`Grant`]s each role holds, and the [`Final`] call that receives the
//! outputs and returns the run's result.
//!
//! The IR states every value. An optional field that is absent means what its doc says, such
//! as no limit or no route, never a default decided elsewhere; defaults belong to whatever
//! writes the IR.
//!
//! Deserialization checks each value on its own, so a deserialized IR holds only well-formed
//! names, images, paths, modes and limits. [`crate::workflow::Workflow::parse`] checks how the
//! parts fit together, and the limits a protocol bounds.

use std::collections::BTreeSet;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};

use serde::{Deserialize, Serialize};

/// Defines a string newtype that holds only the values `$check` accepts.
macro_rules! checked_string {
    ($(#[$attr:meta])* $name:ident, $check:ident) => {
        $(#[$attr])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
        pub struct $name(Cow<'static, str>);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = String;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                $check(&value)?;
                Ok(Self(Cow::Owned(value)))
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0.into_owned()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

pub mod argument;
mod asset;
mod container;
mod final_call;
mod grant;
mod job;
mod label;
mod session;
mod values;

pub use argument::{Argument, ArgumentType, ArgumentValue, OutputCall};
pub use asset::{Asset, AssetFile, AssetFiles, MAX_ASSET_FILES};
pub use container::{CompanionName, Container, MAX_LABEL_BYTES};
pub use final_call::{Final, FinalBody};
pub use grant::{Body, Function, Grant, OutputMode};
pub use job::JobFunction;
pub use label::{Label, Root};
pub use session::{NamedSession, Session};
pub use values::{
    AbsolutePath, Argv, AssetPath, CpuFlag, CpuModel, GpuModel, HeaderName, HttpsUrl, Image,
    JsonPointer, Mode, ModelName, Models, Name, RelativePath, RolePath, Sha256Digest, WorkflowName,
};

pub use crate::env::{Env, EnvVar};

/// A struct that a body is read into, [`Body`] or [`FinalBody`].
///
/// A reader that builds the IR from a task's values reads either from a function that a `def`
/// makes, so that the task can't give the body a signature of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyStruct {
    /// A job's body, which takes its caller's arguments.
    Job,
    /// The final call's body, which has no caller to give it any.
    Final,
}

impl BodyStruct {
    /// The body struct whose name, as it gives `serde`'s `deserialize_struct`, is `name`.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "Body" => Some(Self::Job),
            "FinalBody" => Some(Self::Final),
            _ => None,
        }
    }
}

/// The IR's root: a workflow as written, which [`crate::workflow::Workflow::parse`] checks.
///
/// During work each agent calls its grants, leases runners and may save an output. The
/// work deadline bounds all agents. Once their sandboxes, calls and leases are gone, the
/// [`Final`] call receives each agent's last saved output and returns its result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Workflow {
    /// The name that `ls` and the run's record give the workflow.
    pub name: WorkflowName,
    /// How long all agents may work, counted from their start, at the latest from the longest
    /// agent startup bound after run start.
    pub deadline_seconds: NonZeroU64,
    /// The sandboxes in declaration order, including at least one agent.
    pub roles: Vec<Role>,
    /// The call that receives the outputs and returns the run's result.
    #[serde(rename = "final")]
    pub final_call: Final,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Role {
    /// How grants, sessions and the final call name the role, unique among the roles.
    pub name: Name,
    /// What an `image()` call gives.
    pub image: Image,
    /// The files that each of the role's sandboxes holds in `main`, never in a companion, each
    /// asset read-only at its path. No two are at one path, or one below another, and an agent's
    /// `dirs` and `files` are outside them. Only a class that holds assets takes the role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<Asset>,
    /// The numeric user and group, neither of them root, that the role's commands run as.
    pub user: User,
    /// What each of the role's sandboxes needs.
    pub needs: Needs,
    /// What runs in the role's sandboxes.
    pub runtime: Runtime,
}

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
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct User {
    /// The user's number.
    pub uid: NonZeroU32,
    /// The group's number.
    pub gid: NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Needs<M = NonZeroU64> {
    /// The CPU limit, in thousandths of a CPU.
    pub cpu_millis: NonZeroU64,
    /// The memory limit, in bytes, a whole number of MiB.
    // Older records may hold any positive byte count, so `M` is generic; execution requires
    // whole MiB.
    pub memory_bytes: M,
    /// The GPUs, of one model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Gpu>,
    /// The flags of the CPU that the role's commands rely on.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cpu_features: BTreeSet<CpuFlag>,
    /// The model of the CPU that the role's sandboxes run on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<CpuModel>,
}

impl<M: Copy> Needs<M> {
    /// The limits that a provider gives each of the role's sandboxes.
    pub fn resources(&self) -> Resources<M> {
        Resources {
            cpu_millis: self.cpu_millis,
            memory_bytes: self.memory_bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Gpu {
    /// How many of them each sandbox has.
    pub count: NonZeroU32,
    /// What each of them is, the same for all.
    pub model: GpuModel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Resources<M = NonZeroU64> {
    /// The CPU limit, in thousandths of a CPU.
    pub cpu_millis: NonZeroU64,
    /// The memory limit, in bytes.
    pub memory_bytes: M,
}

/// The thousandths of a CPU in a CPU, the unit of a CPU limit ([`Resources::cpu_millis`]).
pub const MILLIS_PER_CPU: u64 = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Runtime {
    /// An agent harness, whose `files`, `stdin` and `env` the agent can read and the record keeps:
    /// keep secrets out of them.
    Agent(AgentRuntime),
    /// A target runs the commands a call's body sends.
    Target(TargetRuntime),
    /// A runner, which runs the commands its lease's holder sends, in a fresh instance for each
    /// lease.
    Runner(RunnerRuntime),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct AgentRuntime {
    /// The command that launches the harness, as the role's user.
    pub command: Command,
    /// Directories to make as the role's user before the command starts, in order of their paths,
    /// each with its `mode`, whatever the umask. Each one's parent is in the image or
    /// among them. A directory that the image has already is kept as it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<Dir>,
    /// Text files to write as the role's user after `dirs`, each with its `mode` as given, whatever
    /// the umask, in a directory that the image has or `dirs` makes. A file that the image has
    /// already fails the agent's start. No path of `dirs` and `files` is given twice, and none is
    /// below a file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<File>,
    /// Prepend this role's grant guide and a task heading to `stdin`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prepend_grant_help: bool,
    /// The task input, which the command reads on its standard input. Absent, empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// How long the agent may keep running after a call of its ends its work. Its ops are
    /// refused meanwhile, while its model route stays open. The agent ends on exit,
    /// at the end of its grace or at the shared deadline, whichever comes first. 0 ends its work
    /// in that call's step.
    pub finalize_grace_seconds: u64,
    /// The agent's routes out, open while it works.
    #[serde(default, skip_serializing_if = "Egress::is_empty")]
    pub egress: Egress,
    /// The functions the agent may call while it works.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<Grant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Dir {
    /// Where it is made.
    pub path: RolePath,
    /// Its permission bits, to which the owner's read, write and search are added.
    pub mode: Mode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct File {
    /// Where it is written.
    pub path: RolePath,
    /// Its permission bits.
    pub mode: Mode,
    /// The text it holds.
    pub content: String,
}

/// Each command runs as the role's user, as an agent's `command` runs, with the holder's argument
/// vector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct RunnerRuntime {
    /// The directory each command starts in.
    pub cwd: AbsolutePath,
    /// Variables added to each command's environment, as an agent's `command.env` is.
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
    /// The containers that each of the runner's sandboxes holds beside its own, each named once
    /// among them. They share the sandbox's lifetime. Each may use all the CPU and memory that the
    /// role's `needs` name, though a provider may have no more than that for all of them together.
    /// Only a class that offers companions takes the runner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub companions: Vec<Companion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Companion {
    /// How a command or a copy names its container.
    pub name: CompanionName,
    /// An image that no target has, if an agent leases the runner.
    pub image: Image,
    /// The user the companion's commands run as.
    pub user: User,
    /// The directory each command starts in.
    pub cwd: AbsolutePath,
    /// Variables added to each command's environment, as an agent's `command.env` is.
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum TargetLifetime {
    /// Each call owns its sandbox until its body ends.
    PerCall,
    /// All work-phase calls use one sandbox, one complete body at a time, which keeps the files
    /// each body leaves, a failed one's too. A call while another's body runs, or while that
    /// body's runner is being deleted, is refused as busy, and isn't charged. Once the sandbox's
    /// session has ended, each later call is refused, and the agents work on. Once the work phase's
    /// calls have ended, the run collects the sandbox's output and deletes it, before the final
    /// call.
    WorkPhase,
}

/// Each command runs as the role's user, as an agent's `command` runs, with the body's argument
/// vector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TargetRuntime {
    /// Which calls share a sandbox. Absent, each call has its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<TargetLifetime>,
    /// The directory each command starts in.
    pub cwd: AbsolutePath,
    /// Variables added to each command's environment, as an agent's `command.env` is.
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
    /// The target's routes out, open while a call's body runs.
    #[serde(default, skip_serializing_if = "Egress::is_empty")]
    pub egress: Egress,
    /// The body's session grants, with fresh quotas per call. A `per_call` sandbox's
    /// commands may also use them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<NamedSession>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Command {
    /// The whole command line; the image's own `ENTRYPOINT` and `CMD` are not used.
    pub argv: Argv,
    /// Variables added to the image's environment. The image's variables come first, then
    /// Pumpkin's own `HOME=/pumpkin/home`, then these, each overriding the ones before. A command
    /// that can make ops then has `sandboxctl`'s directory put first on `PATH`.
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
    /// The directory the command starts in.
    pub cwd: AbsolutePath,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Egress {
    /// The routes to the upstreams' models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRoute>,
}

impl Egress {
    pub fn is_empty(&self) -> bool {
        let Self { model } = self;
        model.is_none()
    }
}

/// The most that a role's model requests through one entry of its route may cost, over all the
/// role's sandboxes, at the prices that the run's configuration gives each model's tokens.
///
/// A run starts only if every kind of token of each model of the entry has a price. What is
/// counted is the tokens that each response through the entry reported, priced once it has ended;
/// one that reported none, or more input read from and written to the cache than input, adds
/// nothing. Once the count reaches the budget, the route refuses each later request through the
/// entry with a 400 that says that its budget is exhausted, and no other entry's. Requests in
/// flight then are answered all the same, so the spend may pass the budget by what they cost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ModelBudget {
    /// Millionths of a US dollar, such as `15 * USD` for $15.
    pub microusd: NonZeroU64,
}

impl ModelBudget {
    /// Whether a spend of `usd`, in US dollars, has reached the budget.
    pub fn spent_by(&self, usd: f64) -> bool {
        // Reached at the budget itself, as `LiteLLM`'s proxy refuses a key once
        // `spend >= max_budget`:
        // https://github.com/BerriAI/litellm/blob/df78b16941697991a736fc224182fa17270420ed/litellm/proxy/auth/auth_checks.py#L6766-L6787
        usd >= self.usd()
    }

    /// `usd`, a sum in US dollars, to the cent at least and to as many more places as the budget
    /// states: `$20.04` beside a budget of `$20.00`.
    pub fn dollars(&self, usd: f64) -> String {
        let mut millionths = self.microusd.get() % 1_000_000;
        let mut places = 6;
        while places > 2 && millionths.is_multiple_of(10) {
            millionths /= 10;
            places -= 1;
        }
        format!("${usd:.places$}")
    }

    fn usd(&self) -> f64 {
        #[expect(
            clippy::cast_precision_loss,
            reason = "exact below 2^53 millionths of a dollar, past any budget's need"
        )]
        let microusd = self.microusd.get() as f64;
        microusd / 1e6
    }
}

/// In US dollars, as [`ModelBudget::dollars`] gives them: `$20.00`, `$0.0005`.
impl fmt::Display for ModelBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.dollars(self.usd()))
    }
}

/// A model route: one entry at least, each for an API in which the role's code writes model
/// requests.
///
/// Each model is in one entry alone for its API, and a request goes through the entry for its
/// API that allows its model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<ApiRoute>", into = "Vec<ApiRoute>")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ModelRoute(Vec<ApiRoute>);

impl ModelRoute {
    /// Its entries, in the IR's order.
    pub fn as_slice(&self) -> &[ApiRoute] {
        &self.0
    }
}

impl TryFrom<Vec<ApiRoute>> for ModelRoute {
    type Error = String;

    fn try_from(entries: Vec<ApiRoute>) -> Result<Self, Self::Error> {
        if entries.is_empty() {
            return Err("no APIs: a model route has an entry for one at least".to_owned());
        }
        let mut seen = BTreeSet::new();
        let mut models = (entries.iter()).flat_map(|entry| {
            (entry.models.as_slice().iter()).map(move |model| (entry.api, model))
        });
        if let Some((api, model)) = models.find(|named| !seen.insert(*named)) {
            return Err(format!(
                "`{model}` is in more than one `{api}` entry: list each model in one entry for \
                 its API"
            ));
        }
        Ok(Self(entries))
    }
}

impl From<ModelRoute> for Vec<ApiRoute> {
    fn from(route: ModelRoute) -> Self {
        route.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ApiRoute {
    /// The API that the requests are written in.
    pub api: Api,
    /// The models that requests may name.
    pub models: Models,
    /// The request headers that the route passes upstream as sent, besides the API's own: those
    /// a client's product adds to it. Any other request header stays behind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<HeaderName>,
    /// The response headers that the route passes back as the upstream sent them, besides the
    /// API's own. Any other response header stays behind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<HeaderName>,
    /// Absent, unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<ModelBudget>,
}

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
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Api {
    /// OpenAI's Responses API.
    Responses,
    /// OpenAI's Chat Completions API, which most clients of a provider that speaks OpenAI's API
    /// write.
    Chat,
    /// Anthropic's Messages API.
    Messages,
    /// Google's Gemini API: its `generateContent` and `streamGenerateContent` methods.
    GenerateContent,
}

impl fmt::Display for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Responses => "responses",
            Self::Chat => "chat",
            Self::Messages => "messages",
            Self::GenerateContent => "generate_content",
        })
    }
}
