use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

mod brought;
pub mod controller;
mod unknown;

pub use brought::{Brought, Sent};
use engine::{BuildKitHost, CredentialHelper, RegistryAddress, RegistryConfig};
use route::{Headers, Key, Serving, UpstreamUrl};
use runtime::{Budgets, TokenPrices};
use schema::ir::{Api, ApiRoute, Argv, ModelName, ModelRoute, Name};
use schema::workflow::{ByRole, Workflow};
use serde::{Deserialize, Deserializer, Serialize, de};
use stdx::Context;
pub use unknown::remove_unknown;
use workspace::Workspace;

pub struct BuildKitConfig {
    pub host: BuildKitHost,
    pub helpers: BTreeMap<RegistryAddress, CredentialHelper>,
}

pub enum Execution {
    Local {
        buildkit: BuildKitConfig,
        containerd: ContainerdConfig,
        provider: Name,
    },
    Remote {
        buildkit: BuildKitConfig,
        providers: BTreeMap<Name, Remote>,
    },
}

pub struct Config {
    pub execution: Execution,
    pub upstreams: Upstreams,
}

pub struct Client {
    pub controller: Controller,
    pub upstreams: Upstreams,
    pub path: PathBuf,
    pub config: Option<String>,
}

enum Target {
    Machine(Config),
    Controllers(Controllers),
}

struct Controllers {
    by_name: BTreeMap<controller::Name, Controller>,
    upstreams: Upstreams,
    path: PathBuf,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct Tables {
    /// A standalone BuildKit daemon, reached through `buildctl`, that builds every provider's
    /// images.
    buildkit: Option<BuildKitTable>,
    /// The OCI registries that remote providers' images are pushed to, and those that a build has
    /// to log in to for a base image, by name.
    registries: Option<BTreeMap<Name, RegistryConfig>>,
    /// The providers that the machine's runs may place roles on, by name, each under the key of
    /// its kind.
    providers: Option<BTreeMap<Name, RawKind>>,
    /// The upstreams that a workflow's model route may reach, by name. Each entry of a route
    /// reaches the one upstream that serves every model it allows.
    #[serde(default)]
    upstreams: Upstreams,
    /// The person's controllers, by a name that the person chooses.
    controllers: Option<BTreeMap<controller::Name, ControllerTable>>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct BuildKitTable {
    /// The daemon's address: `unix://<absolute-path>`, such as
    /// `unix:///run/buildkit/buildkitd.sock`, or `tcp://<host>:<port>`.
    host: BuildKitHost,
}

/// The keys of `pumpkin.toml`.
#[cfg(feature = "schemars")]
pub fn schema() -> schemars::Schema {
    schemars::schema_for!(Tables)
}

pub struct Controller {
    pub name: controller::Name,
    pub address: controller::Address,
    pub start: Option<Argv>,
    pub providers: BTreeMap<Name, Brought>,
}

#[derive(Deserialize)]
#[serde(expecting = "a table of the controller's `address`, and its `start` and `providers`")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct ControllerTable {
    /// The address of its sshd.
    address: controller::Address,
    /// The command that starts its machine, if that is off at times. While the address doesn't
    /// answer, every command but `ls` and `show` runs it again and again, so it has to succeed, and
    /// change nothing, while the machine runs or still stops. It gets no terminal, and is killed
    /// after a minute.
    start: Option<Argv>,
    /// The person's own providers, by name, which their runs there may place roles on too. Each is
    /// a table `program` with the keys of `providers.<name>.program`. Its `images` are in one of
    /// the controller's `registries`. A controller that runs its roles on containerd takes none.
    #[serde(default)]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "BTreeMap<Name, provider_programs::Settings>")
    )]
    providers: BTreeMap<Name, Brought>,
}

impl Controller {
    fn of(name: controller::Name, table: ControllerTable) -> Self {
        let ControllerTable {
            address,
            start,
            providers,
        } = table;
        Self {
            name,
            address,
            start,
            providers,
        }
    }
}

#[derive(Deserialize)]
#[serde(expecting = "a table of the provider's settings, which may be empty")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ContainerdConfig {
    /// The absolute path of the daemon's Unix socket.
    #[serde(default = "default_containerd_socket")]
    pub socket: PathBuf,
    /// The containerd namespace, which BuildKit's containerd worker shares.
    #[serde(default = "default_containerd_namespace")]
    pub namespace: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_default_read_idle(idle: &route::ReadIdle) -> bool {
    *idle == route::ReadIdle::default()
}

fn default_containerd_socket() -> PathBuf {
    PathBuf::from(containerd::DEFAULT_SOCKET)
}

fn default_containerd_namespace() -> String {
    "pumpkin".to_owned()
}

impl ContainerdConfig {
    fn validate(&self, provider: &Name) -> Result<(), String> {
        let table = format!("[providers.{provider}.containerd]");
        if !self.socket.is_absolute() {
            return Err(format!(
                "`{table} socket` is `{}`: give an absolute path, such as `{}`",
                self.socket.display(),
                containerd::DEFAULT_SOCKET
            ));
        }
        containerd::parse_namespace(&self.namespace)
            .map(|_| ())
            .map_err(|error| format!("`{table} namespace`: {error}"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
enum RawKind {
    /// Sandboxes on the machine's containerd daemon. Its one class, `container`, offers the
    /// machine's online CPUs and its memory, the CPU flags that /proc/cpuinfo lists for every
    /// CPU, no CPU model, and no GPU.
    Containerd(ContainerdConfig),
    /// Sandboxes that a program makes.
    Program(provider_programs::Table),
}

/// A provider that is a program, and the registry of its images.
pub struct Remote {
    pub settings: provider_programs::Table,
    pub registry: RegistryConfig,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Upstreams(BTreeMap<Name, Upstream>);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct Upstream {
    /// The base URL of its API: the URL of the API's endpoint without the endpoint's own path,
    /// such as `https://api.anthropic.com/v1` for Anthropic's Messages API. It is https, or http
    /// to a loopback IP address, such as 127.0.0.1 but not localhost. It has no query or fragment,
    /// and loses a trailing `/`.
    #[serde(deserialize_with = "base")]
    url: String,
    /// The path of the file that holds its key. The route sends the key in the header that its API
    /// takes for it. A controller's job is sent the keys alone that its run uses.
    key_file: PathBuf,
    /// The longest a single upstream read may wait, in seconds. The request deadline still applies.
    #[serde(default, skip_serializing_if = "is_default_read_idle")]
    #[cfg_attr(feature = "schemars", schemars(extend("default" = route::ReadIdle::default())))]
    idle_read_timeout_seconds: route::ReadIdle,
    /// The models it serves. No model is listed twice, under one upstream or two.
    models: Vec<Model>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct Model {
    /// The name that a route allows.
    name: ModelName,
    /// The name that the upstream takes for it.
    upstream_name: ModelName,
    /// What the model's tokens cost. A model without it has no cost, nor has one whose responses
    /// report a kind of token that its prices lack.
    #[serde(skip_serializing_if = "Option::is_none")]
    usd_per_mtok: Option<TokenPrices>,
}

impl Execution {
    fn of(
        buildkit: BuildKitConfig,
        raw: BTreeMap<Name, RawKind>,
        registries: &BTreeMap<Name, RegistryConfig>,
    ) -> Result<Self, String> {
        let mut local = Vec::new();
        let mut remote = Vec::new();
        for (name, kind) in raw {
            match kind {
                RawKind::Containerd(containerd) => local.push((name, containerd)),
                RawKind::Program(settings) => remote.push((name, settings)),
            }
        }
        let Some((provider, containerd)) = local.pop() else {
            return Self::remote(buildkit, remote, registries);
        };
        if !local.is_empty() {
            let others: Vec<String> = local.iter().map(|(name, _)| format!("`{name}`")).collect();
            return Err(format!(
                "providers {} and `{provider}` are each of kind `containerd`, so each would offer \
                 this machine's CPUs and memory: keep one of them",
                others.join(", ")
            ));
        }
        if !remote.is_empty() {
            let remote: Vec<String> = remote.iter().map(|(name, _)| format!("`{name}`")).collect();
            return Err(format!(
                "provider `{provider}` is of kind `containerd`, beside {}: a machine runs its \
                 roles either locally on one `containerd` provider or on remote providers, of kind \
                 `program`, so keep `{provider}` alone, or remove it",
                remote.join(" and ")
            ));
        }
        containerd.validate(&provider)?;
        Ok(Self::Local {
            buildkit,
            containerd,
            provider,
        })
    }

    fn remote(
        buildkit: BuildKitConfig,
        raw: Vec<(Name, provider_programs::Table)>,
        registries: &BTreeMap<Name, RegistryConfig>,
    ) -> Result<Self, String> {
        if raw.is_empty() {
            return Err(format!(
                "`[providers]` names no provider: name one in `[providers.<name>.<kind>]`, as {} \
                 says",
                reference()
            ));
        }
        let mut providers = BTreeMap::new();
        for (name, settings) in raw {
            let registry = resolve_registry(&name, &settings.images().registry, registries)?;
            providers.insert(name, Remote { settings, registry });
        }
        Ok(Self::Remote {
            buildkit,
            providers,
        })
    }
}

pub struct Models {
    pub servings: ByRole<Vec<Serving>>,
    pub budgets: Budgets,
    pub prices: BTreeMap<ModelName, TokenPrices>,
}

impl Upstreams {
    pub fn models(&self, workflow: &Workflow) -> Result<Models, String> {
        let servings = workflow.by_role(|(role, _)| match workflow.model(role) {
            Some(route) => self.serving(route),
            None => Ok(Vec::new()),
        })?;
        let prices = self.prices();
        let budgets = runtime::budgets(workflow, &prices)?;
        Ok(Models {
            servings,
            budgets,
            prices,
        })
    }

    /// Whether they serve `workflow`. This reads no key, as who checks a task may have none.
    pub fn suit(&self, workflow: &Workflow) -> Result<(), String> {
        self.used(workflow)?;
        runtime::budgets(workflow, &self.prices()).map(drop)
    }

    fn serving(&self, route: &ModelRoute) -> Result<Vec<Serving>, String> {
        route
            .as_slice()
            .iter()
            .map(|entry| self.serves(entry))
            .collect()
    }

    fn prices(&self) -> BTreeMap<ModelName, TokenPrices> {
        let models = self.0.values().flat_map(|upstream| &upstream.models);
        let priced = models.filter_map(|model| Some((model.name.clone(), model.usd_per_mtok?)));
        priced.collect()
    }

    /// Those that `workflow` reaches. A team's file names more than a member has the keys of.
    fn used(&self, workflow: &Workflow) -> Result<Self, String> {
        let mut used = BTreeMap::new();
        for (role, _) in workflow.roles() {
            for entry in workflow
                .model(role)
                .into_iter()
                .flat_map(ModelRoute::as_slice)
            {
                let (name, upstream) = self.serving_entry(entry)?;
                used.insert(name.clone(), upstream.clone());
            }
        }
        Ok(Self(used))
    }

    fn serving_entry(&self, entry: &ApiRoute) -> Result<(&Name, &Upstream), String> {
        let models = entry.models.as_slice();
        let serves = |upstream: &Upstream| {
            let served =
                |model: &ModelName| upstream.models.iter().any(|served| served.name == *model);
            models.iter().all(served)
        };
        let fix = if self.0.is_empty() {
            "add an `[upstreams.<name>]` that lists them"
        } else {
            "list them all under one"
        };
        (self.0.iter())
            .find(|(_, upstream)| serves(upstream))
            .ok_or_else(|| {
                let named: Vec<String> = models.iter().map(|model| format!("`{model}`")).collect();
                format!(
                    "no upstream serves every model that the workflow's route allows, {}: {fix}",
                    named.join(", ")
                )
            })
    }

    fn serves(&self, entry: &ApiRoute) -> Result<Serving, String> {
        let ApiRoute {
            api,
            models: _,
            request_headers,
            response_headers,
            budget: _,
        } = entry;
        let (name, upstream) = self.serving_entry(entry)?;
        let Upstream {
            url,
            key_file,
            idle_read_timeout_seconds,
            models,
        } = upstream;
        let models = models
            .iter()
            .map(|model| (model.name.clone(), model.upstream_name.clone()));
        Ok(Serving {
            name: name.clone(),
            api: *api,
            url: UpstreamUrl::try_from(endpoint(url, *api))?,
            key: Key::read(key_file)?,
            read_idle: *idle_read_timeout_seconds,
            models: models.collect(),
            headers: Headers {
                request: request_headers.clone(),
                response: response_headers.clone(),
            },
        })
    }
}

fn base<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let url = String::deserialize(deserializer)?;
    if url.contains(['?', '#']) {
        return Err(de::Error::custom(
            "the upstream's URL has a query or a fragment: name the API's base URL alone, below \
             which the route reaches each API's endpoint",
        ));
    }
    let base = url.trim_suffix('/').to_owned();
    UpstreamUrl::try_from(base.clone()).map_err(de::Error::custom)?;
    Ok(base)
}

fn endpoint(base: &str, api: Api) -> String {
    let path = match api {
        Api::Responses => "/responses",
        Api::Chat => "/chat/completions",
        Api::Messages => "/messages",
        Api::GenerateContent => "/models",
    };
    format!("{base}{path}")
}

pub fn read(path: &Path) -> Result<Config, String> {
    machine(path, &text(path)?)
}

fn text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| unread(path, &error))
}

fn reference() -> String {
    workspace::docs("configuration.md")
}

fn unread(path: &Path, error: &io::Error) -> String {
    format!(
        "the configuration {} can't be read ({error}): write one there, as {} says, or name \
         another file with `--config`",
        path.display(),
        reference()
    )
}

pub struct ForCheck {
    pub upstreams: Upstreams,
    pub local: Option<Execution>,
}

pub fn for_check(path: &Path) -> Result<ForCheck, String> {
    Ok(match target(path, &text(path)?)? {
        Target::Machine(Config {
            execution,
            upstreams,
        }) => ForCheck {
            upstreams,
            local: Some(execution),
        },
        Target::Controllers(Controllers { upstreams, .. }) => ForCheck {
            upstreams,
            local: None,
        },
    })
}

pub fn parse(path: &Path, text: &str) -> Result<Config, String> {
    machine(path, text)
}

fn machine(path: &Path, text: &str) -> Result<Config, String> {
    match target(path, text)? {
        Target::Machine(config) => Ok(config),
        Target::Controllers(_) => Err(format!(
            "{}: it names `[controllers]`, and so no local providers of this machine's: name a \
             configuration with `[buildkit]` with `--config`",
            path.display()
        )),
    }
}

pub fn default_path() -> Result<PathBuf, String> {
    unnamed()
}

/// A team's, beside the launcher in its repository, or else the person's own.
fn unnamed() -> Result<PathBuf, String> {
    if let Ok(workspace) = Workspace::find() {
        let beside = workspace.parent().join("pumpkin.toml");
        if beside.try_exists().unwrap_or(true) {
            return Ok(beside);
        }
    }
    Ok(workspace::home("name the configuration with `--config`")?
        .join(".config/pumpkin/pumpkin.toml"))
}

pub enum Unreached {
    Broken(String),
    Unnamed(String),
}

impl From<Unreached> for String {
    fn from(unreached: Unreached) -> Self {
        match unreached {
            Unreached::Broken(why) | Unreached::Unnamed(why) => why,
        }
    }
}

pub fn client(
    config: Option<&str>,
    controller: Option<&controller::Name>,
) -> Result<Option<Client>, Unreached> {
    let path = match (config, controller) {
        (Some(config), _) => PathBuf::from(config),
        (None, Some(_)) => unnamed().map_err(Unreached::Broken)?,
        (None, None) => match unnamed() {
            Ok(path) => path,
            Err(_) => return Ok(None),
        },
    };
    let text = match (fs::read_to_string(&path), controller) {
        (Ok(text), _) => text,
        (Err(error), Some(name)) => {
            return Err(Unreached::Broken(format!(
                "the configuration {} can't be read ({error}): write one there that names \
                 `[controllers.{name}]`, as {} says",
                path.display(),
                reference()
            )));
        }
        (Err(error), None) if error.kind() == ErrorKind::NotFound && config.is_none() => {
            return Ok(None);
        }
        (Err(error), None) => return Err(Unreached::Broken(unread(&path, &error))),
    };
    match (target(&path, &text).map_err(Unreached::Broken)?, controller) {
        (Target::Controllers(controllers), named) => {
            let absolute = |config| workspace::absolute_utf8(config, "the configuration");
            let config = config
                .map(absolute)
                .transpose()
                .map_err(Unreached::Broken)?;
            chosen(controllers, named, config)
                .map(Some)
                .map_err(Unreached::Unnamed)
        }
        (Target::Machine(_), None) => Ok(None),
        (Target::Machine(_), Some(name)) => Err(Unreached::Unnamed(format!(
            "{}: it names no `[controllers]`, so no controller `{name}`, as its runs go to its own \
             providers: leave out `--controller`, or name `[controllers.{name}]` there",
            path.display()
        ))),
    }
}

fn chosen(
    controllers: Controllers,
    name: Option<&controller::Name>,
    config: Option<String>,
) -> Result<Client, String> {
    let Controllers {
        mut by_name,
        upstreams,
        path,
    } = controllers;
    let names: Vec<String> = by_name.keys().map(|name| format!("`{name}`")).collect();
    let picked = match name {
        Some(name) => by_name.remove(name),
        None if by_name.len() == 1 => by_name.into_values().next(),
        None => None,
    };
    let Some(controller) = picked else {
        return Err(match name {
            Some(name) => format!(
                "{}: it names no controller `{name}`: name one of {} with `--controller`",
                path.display(),
                names.join(", ")
            ),
            None => format!(
                "{}: it names several controllers, {}: name one with `--controller`",
                path.display(),
                names.join(", ")
            ),
        });
    };
    Ok(Client {
        controller,
        upstreams,
        path,
        config,
    })
}

fn target(path: &Path, text: &str) -> Result<Target, String> {
    let Tables {
        buildkit,
        registries,
        mut providers,
        mut upstreams,
        mut controllers,
    } = unknown::parse(path, text)?;
    unique(&upstreams).context(path.display())?;
    let dir = path.parent().unwrap_or(Path::new(""));
    let keys = (upstreams.0.values_mut()).map(|upstream| &mut upstream.key_file);
    let own = providers.iter_mut().flat_map(BTreeMap::values_mut);
    let own = own.filter_map(|kind| match kind {
        RawKind::Program(table) => Some(table),
        RawKind::Containerd(_) => None,
    });
    let brought = controllers.iter_mut().flat_map(BTreeMap::values_mut);
    let brought = brought.flat_map(|table| table.providers.values_mut());
    let brought = brought.map(|Brought::Program(table)| table);
    let mut paths: Vec<&mut PathBuf> = keys.collect();
    for table in own.chain(brought) {
        table.names_each_once().context(path.display())?;
        paths.extend(table.program.path());
        paths.extend(table.files.values_mut());
    }
    for named in paths {
        *named = resolved(dir, named).context(path.display())?;
    }
    if let Some(controllers) = controllers {
        return controllers_target(
            path,
            controllers,
            upstreams,
            &[
                ("`[buildkit]`", buildkit.is_some()),
                ("`[registries]`", registries.is_some()),
                ("`[providers]`", providers.is_some()),
            ],
        );
    }
    let execution = execution_of(path, buildkit, &registries.unwrap_or_default(), providers)?;
    Ok(Target::Machine(Config {
        execution,
        upstreams,
    }))
}

/// A path that a configuration in `dir` names, absolute, as a reap may need it from elsewhere.
fn resolved(dir: &Path, path: &Path) -> Result<PathBuf, String> {
    let named = match path.strip_prefix("~") {
        Ok(below) => workspace::home("give the path without `~`")?.join(below),
        Err(_) => dir.join(path),
    };
    std::path::absolute(&named).context(named.display())
}

fn execution_of(
    path: &Path,
    buildkit: Option<BuildKitTable>,
    registries: &BTreeMap<Name, RegistryConfig>,
    providers: Option<BTreeMap<Name, RawKind>>,
) -> Result<Execution, String> {
    let Some(BuildKitTable { host }) = buildkit else {
        return Err(format!(
            "{}: `[buildkit]` is missing: name `[buildkit]` or `[controllers.<name>]`, as {} says",
            path.display(),
            reference()
        ));
    };
    let Some(providers) = providers else {
        return Err(format!(
            "{}: `[providers.<name>.<kind>]` is missing: name it, or `[controllers.<name>]`, as \
             {} says",
            path.display(),
            reference()
        ));
    };
    let helpers = helpers(registries).context(path.display())?;
    let buildkit = BuildKitConfig { host, helpers };
    Execution::of(buildkit, providers, registries).context(path.display())
}

fn helpers(
    registries: &BTreeMap<Name, RegistryConfig>,
) -> Result<BTreeMap<RegistryAddress, CredentialHelper>, String> {
    let mut helpers = BTreeMap::new();
    for registry in registries.values() {
        let Some(helper) = &registry.credential_helper else {
            continue;
        };
        let other = helpers.insert(registry.address.clone(), helper.clone());
        if let Some(other) = other.filter(|other| other != helper) {
            return Err(format!(
                "`[registries]` gives `{}` two credential helpers, `{other}` and `{helper}`, but a \
                 build logs in to a registry with one: keep one of them",
                registry.address
            ));
        }
    }
    Ok(helpers)
}

fn controllers_target(
    path: &Path,
    controllers: BTreeMap<controller::Name, ControllerTable>,
    upstreams: Upstreams,
    machine_tables: &[(&str, bool)],
) -> Result<Target, String> {
    let beside: Vec<&str> = machine_tables
        .iter()
        .filter_map(|(table, given)| given.then_some(*table))
        .collect();
    if !beside.is_empty() {
        return Err(format!(
            "{}: it names `[controllers]` beside {}: a machine's runs go either to its \
             controllers or to its own providers, so keep `[controllers]`, beside `[upstreams]`, \
             or remove it",
            path.display(),
            beside.join(" and ")
        ));
    }
    if controllers.is_empty() {
        return Err(format!(
            "{}: `[controllers]` names no controller: name each in `[controllers.<name>]`, as {} \
             says",
            path.display(),
            reference()
        ));
    }
    let controllers = (controllers.into_iter())
        .map(|(name, table)| (name.clone(), Controller::of(name, table)))
        .collect();
    Ok(Target::Controllers(Controllers {
        by_name: controllers,
        upstreams,
        path: path.to_owned(),
    }))
}

fn resolve_registry(
    provider: &Name,
    registry: &Name,
    registries: &BTreeMap<Name, RegistryConfig>,
) -> Result<RegistryConfig, String> {
    registries.get(registry).cloned().ok_or_else(|| {
        format!(
            "provider `{provider}` names registry `{registry}`, which `[registries]` doesn't \
             declare: add `[registries.{registry}]`"
        )
    })
}

impl Client {
    /// What a job that runs `workflow` is sent.
    pub fn sent(&self, workflow: &Workflow) -> Result<Sent, String> {
        Ok(Sent {
            controller: self.controller.name.clone(),
            upstreams: self.upstreams.used(workflow)?,
            providers: self.controller.providers.clone(),
        })
    }
}

fn unique(upstreams: &Upstreams) -> Result<(), String> {
    let mut models = BTreeSet::new();
    for upstream in upstreams.0.values() {
        let listed = &upstream.models;
        if let Some(model) = listed.iter().find(|model| !models.insert(&model.name)) {
            return Err(format!(
                "`{}` is listed more than once: list each model once, under the upstream that \
                 serves it",
                model.name.as_str().escape_debug()
            ));
        }
    }
    Ok(())
}
