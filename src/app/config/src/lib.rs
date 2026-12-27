use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

mod client_part;
pub mod controller;
mod unknown;

use carrier::GatewayAddress;
pub use client_part::ClientPartKind;
use engine::{BuildKitConfig, RegistryConfig};
use route::{Headers, Key, Serving, UpstreamUrl};
use runtime::{Budgets, TokenPrices};
use schema::ir::{Api, ApiRoute, ModelName, ModelRoute, Name};
use schema::workflow::{ByRole, Workflow};
use serde::{Deserialize, Deserializer, Serialize, de};
use stdx::Context;
pub use unknown::remove_unknown;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientParts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modal: Option<modal::ClientPart>,
}

pub enum Execution {
    Local {
        buildkit: BuildKitConfig,
        containerd: ContainerdConfig,
        provider: Name,
    },
    Remote {
        buildkit: BuildKitConfig,
        providers: Providers<RemoteKind>,
    },
}

pub struct Config {
    pub execution: Execution,
    pub gateway: Gateway,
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
    buildkit: Option<BuildKitConfig>,
    /// The OCI registries of remote providers' images, by name.
    registries: Option<BTreeMap<Name, RegistryConfig>>,
    /// The providers that the machine's runs may place roles on, by name, each under the key of
    /// its kind.
    providers: Option<BTreeMap<Name, RawKind>>,
    /// Where the gateway meets the sandboxes that dial it over a network.
    gateway: Option<Gateway>,
    /// The upstreams that a workflow's model route may reach, by name. Each entry of a route
    /// reaches the one upstream that serves every model it allows.
    #[serde(default)]
    upstreams: Upstreams,
    /// The person's controllers, by name, each under the key of how the client finds it. The name
    /// is the `name` of its settings' `[deployment]`.
    controllers: Option<BTreeMap<controller::Name, ControllerTable>>,
}

/// The keys of `pumpkin.toml`.
#[cfg(feature = "schemars")]
pub fn schema() -> schemars::Schema {
    schemars::schema_for!(Tables)
}

pub struct Controller {
    pub name: controller::Name,
    pub find: Find,
}

#[derive(Clone)]
pub enum Find {
    Ec2 {
        region: aws::Region,
        interface: Interface,
        parts: ClientParts,
    },
    Address(controller::Address),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema, Serialize))]
pub enum Interface {
    /// Its private address, which a machine in the controller's VPC reaches, or one behind a VPN
    /// that translates its addresses into the VPC's.
    #[default]
    PrivateIp,
    /// The public IPv4 address that EC2 gives it at each start, which a machine reaches from an
    /// address that deploy/aws's `ssh_from` lists.
    PublicIp,
}

impl Interface {
    pub fn address(self) -> &'static str {
        match self {
            Self::PrivateIp => "private address",
            Self::PublicIp => "public address",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
enum ControllerTable {
    /// One that deploy/aws made: the client finds it by its tag, starts it if it's stopped, and
    /// reaches it at the address `ssh_interface` names.
    Aws(AwsController),
    /// One elsewhere, which the client never starts.
    Ssh(SshController),
}

#[derive(Deserialize)]
#[serde(expecting = "a table of the controller's `region`, and its `ssh_interface` and `modal`")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct AwsController {
    /// The AWS region that deploy/aws was applied in.
    region: aws::Region,
    /// Which of the instance's addresses the client reaches sshd at.
    #[serde(default)]
    ssh_interface: Interface,
    /// The Modal provider that the controller's runs may place roles on, whose other settings the
    /// controller gives.
    modal: Option<modal::ClientPart>,
}

#[derive(Deserialize)]
#[serde(expecting = "a table of the controller's `address`")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct SshController {
    /// The address of its sshd.
    address: controller::Address,
}

impl Controller {
    fn parts(&self) -> &ClientParts {
        static NONE: ClientParts = ClientParts { modal: None };
        match &self.find {
            Find::Ec2 { parts, .. } => parts,
            Find::Address(_) => &NONE,
        }
    }

    fn of(name: controller::Name, table: ControllerTable) -> Self {
        let find = match table {
            ControllerTable::Aws(AwsController {
                region,
                ssh_interface,
                modal,
            }) => Find::Ec2 {
                region,
                interface: ssh_interface,
                parts: ClientParts { modal },
            },
            ControllerTable::Ssh(SshController { address }) => Find::Address(address),
        };
        Self { name, find }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sent {
    pub controller: controller::Name,
    #[serde(default)]
    pub upstreams: Upstreams,
    #[serde(default)]
    pub parts: ClientParts,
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
    /// Sandboxes on EC2 instances of their own, in the envelope that its settings name, which dial
    /// the private address of `[gateway]`. The provider runs AWS CLI v2 as `aws` from `PATH`, with
    /// the credentials that `aws` finds, such as the instance's role.
    Ec2(ec2::Settings),
    /// Sandboxes in a Modal workspace, each behind Modal's TLS tunnel. The provider runs
    /// pumpkin-modal.py with `uv` from `PATH`.
    Modal(modal::Settings),
}

enum RemoteRaw {
    Ec2(ec2::Settings),
    Modal(modal::Settings),
}

pub enum RemoteKind {
    Ec2 {
        settings: ec2::Settings,
        registry: RegistryConfig,
    },
    Modal {
        settings: modal::Settings,
        registry: RegistryConfig,
    },
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Gateway {
    /// This machine's address on the envelope's network, with a port that the envelope's
    /// security group allows, which EC2 sandboxes dial. A run that places a role on EC2 needs it.
    #[serde(default, deserialize_with = "address")]
    pub private: Option<GatewayAddress>,
}

pub struct Providers<T>(BTreeMap<Name, T>);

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
    /// The file that holds its key, below this file's directory unless the path is absolute. The
    /// route sends the key in the header that its API takes for it.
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
        registries: Option<BTreeMap<Name, RegistryConfig>>,
    ) -> Result<Self, String> {
        let mut local = Vec::new();
        let mut remote = Vec::new();
        for (name, kind) in raw {
            match kind {
                RawKind::Containerd(containerd) => local.push((name, containerd)),
                RawKind::Ec2(settings) => remote.push((name, RemoteRaw::Ec2(settings))),
                RawKind::Modal(settings) => remote.push((name, RemoteRaw::Modal(settings))),
            }
        }
        let Some((provider, containerd)) = local.pop() else {
            return Self::remote(buildkit, remote, &registries.unwrap_or_default());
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
                 roles either locally on one `containerd` provider or on remote providers (`ec2` \
                 and `modal`), so keep `{provider}` alone, or remove it",
                remote.join(" and ")
            ));
        }
        if registries.is_some() {
            return Err(format!(
                "`[registries]` can't be used with provider `{provider}`, of kind `containerd`, \
                 whose images stay on this machine: remove `[registries]`, or replace \
                 `{provider}` with remote providers (`ec2` and `modal`)"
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
        raw: Vec<(Name, RemoteRaw)>,
        registries: &BTreeMap<Name, RegistryConfig>,
    ) -> Result<Self, String> {
        if raw.is_empty() {
            return Err(format!(
                "`[providers]` names no provider: name one in `[providers.<name>.<kind>]`, as {} \
                 says",
                reference()
            ));
        }
        let mut remote_providers = BTreeMap::new();
        let mut used_registries = BTreeSet::new();
        for (name, kind) in raw {
            match kind {
                RemoteRaw::Ec2(settings) => {
                    let registry_name = &settings.images().registry;
                    let registry = resolve_registry(&name, registry_name, registries)?;
                    used_registries.insert(registry_name.clone());
                    remote_providers.insert(name, RemoteKind::Ec2 { settings, registry });
                }
                RemoteRaw::Modal(settings) => {
                    let registry_name = &settings.images().registry;
                    let registry = resolve_registry(&name, registry_name, registries)?;
                    used_registries.insert(registry_name.clone());
                    remote_providers.insert(name, RemoteKind::Modal { settings, registry });
                }
            }
        }
        check_unused_registries(registries, &used_registries)?;
        Ok(Self::Remote {
            buildkit,
            providers: Providers(remote_providers),
        })
    }
}

fn remove_providers(tables: &mut toml::Table, kind: ClientPartKind) {
    let providers = tables
        .get_mut("providers")
        .and_then(toml::Value::as_table_mut);
    let Some(providers) = providers else {
        return;
    };
    let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(providers)
        .into_iter()
        .partition(|(_, kinds)| kinds.get(kind.name()).is_some_and(toml::Value::is_table));
    let kept_registries: BTreeSet<String> = kept.iter().filter_map(registry_of).collect();
    let unused: BTreeSet<String> = (removed.iter())
        .filter_map(registry_of)
        .filter(|registry| !kept_registries.contains(registry))
        .collect();
    providers.extend(kept);
    let registries = tables
        .get_mut("registries")
        .and_then(toml::Value::as_table_mut);
    if let Some(registries) = registries {
        registries.retain(|name, _| !unused.contains(name));
    }
}

fn registry_of((_, kinds): &(String, toml::Value)) -> Option<String> {
    #[derive(Deserialize)]
    struct Imaged {
        images: Images,
    }
    #[derive(Deserialize)]
    struct Images {
        registry: String,
    }
    let kinds = kinds.as_table()?;
    (kinds.values()).find_map(|settings| {
        let Imaged { images } = settings.clone().try_into().ok()?;
        Some(images.registry)
    })
}

fn check_unused_registries(
    registries: &BTreeMap<Name, RegistryConfig>,
    used: &BTreeSet<Name>,
) -> Result<(), String> {
    let unused: Vec<String> = registries
        .keys()
        .filter(|name| !used.contains(*name))
        .map(|name| format!("`[registries.{name}]`"))
        .collect();
    if unused.is_empty() {
        return Ok(());
    }
    let (is, it) = if unused.len() == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    Err(format!(
        "{} {is} unused: reference {it} from a provider's `images.registry` or remove {it}",
        unused.join(", ")
    ))
}

impl<T> Providers<T> {
    pub fn by_name(&self) -> &BTreeMap<Name, T> {
        &self.0
    }

    pub fn get(&self, name: &Name) -> Option<&T> {
        self.0.get(name)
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

    pub fn key_files(&self) -> impl ExactSizeIterator<Item = String> {
        self.0.keys().map(key_file)
    }

    pub fn keys_in(&mut self, dir: &Path) {
        for (name, upstream) in &mut self.0 {
            upstream.key_file = dir.join(key_file(name));
        }
    }

    fn serves(&self, entry: &ApiRoute) -> Result<Serving, String> {
        let ApiRoute {
            api,
            models,
            request_headers,
            response_headers,
            budget: _,
        } = entry;
        let serves = |upstream: &Upstream| {
            let served =
                |model: &ModelName| upstream.models.iter().any(|served| served.name == *model);
            models.as_slice().iter().all(served)
        };
        let fix = if self.0.is_empty() {
            "add an `[upstreams.<name>]` that lists them"
        } else {
            "list them all under one"
        };
        let Some((name, upstream)) = self.0.iter().find(|(_, upstream)| serves(upstream)) else {
            let named: Vec<String> = models
                .as_slice()
                .iter()
                .map(|model| format!("`{model}`"))
                .collect();
            return Err(format!(
                "no upstream serves every model that the workflow's route allows, {}: {fix}",
                named.join(", ")
            ));
        };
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

fn address<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<GatewayAddress>, D::Error> {
    let address = String::deserialize(deserializer)?;
    let parsed: SocketAddr = address.parse().map_err(|_| {
        de::Error::custom(format!(
            "`{}` is not an IP address and a port: name one such as `172.31.0.10:7433`",
            address.escape_debug()
        ))
    })?;
    GatewayAddress::try_from(parsed)
        .map(Some)
        .map_err(de::Error::custom)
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
    pub local: Option<(Execution, Gateway)>,
}

pub fn for_check(path: &Path) -> Result<ForCheck, String> {
    Ok(match target(path, &text(path)?)? {
        Target::Machine(Config {
            execution,
            gateway,
            upstreams,
        }) => ForCheck {
            upstreams,
            local: Some((execution, gateway)),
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
    below_home()
}

fn below_home() -> Result<PathBuf, String> {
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
        (None, Some(_)) => below_home().map_err(Unreached::Broken)?,
        (None, None) => match below_home() {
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
        providers,
        gateway,
        mut upstreams,
        controllers,
    } = unknown::parse(path, text)?;
    unique(&upstreams).context(path.display())?;
    let dir = path.parent().unwrap_or(Path::new(""));
    for upstream in upstreams.0.values_mut() {
        upstream.key_file = dir.join(&upstream.key_file);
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
                ("`[gateway]`", gateway.is_some()),
            ],
        );
    }
    let execution = execution_of(path, buildkit, registries, providers)?;
    Ok(Target::Machine(Config {
        execution,
        gateway: gateway.unwrap_or_default(),
        upstreams,
    }))
}

fn execution_of(
    path: &Path,
    buildkit: Option<BuildKitConfig>,
    registries: Option<BTreeMap<Name, RegistryConfig>>,
    providers: Option<BTreeMap<Name, RawKind>>,
) -> Result<Execution, String> {
    let Some(buildkit) = buildkit else {
        return Err(format!(
            "{}: `[buildkit]` is missing: name `[buildkit]` or `[controllers.<name>.<kind>]`, as {} says",
            path.display(),
            reference()
        ));
    };
    let Some(providers) = providers else {
        return Err(format!(
            "{}: `[providers.<name>.<kind>]` is missing: name it, or `[controllers.<name>.<kind>]`, as \
             {} says",
            path.display(),
            reference()
        ));
    };
    Execution::of(buildkit, providers, registries).context(path.display())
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
            "{}: `[controllers]` names no controller: name each in `[controllers.<name>.<kind>]`, as {} \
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
    pub fn sent(&self) -> (Sent, Vec<PathBuf>) {
        let mut upstreams = self.upstreams.clone();
        let mut keys = Vec::new();
        for (name, upstream) in &mut upstreams.0 {
            keys.push(std::mem::replace(
                &mut upstream.key_file,
                key_file(name).into(),
            ));
        }
        let controller = self.controller.name.clone();
        let sent = Sent {
            controller,
            upstreams,
            parts: self.controller.parts().clone(),
        };
        (sent, keys)
    }

    pub fn credentials(&self) -> Result<BTreeMap<ClientPartKind, Vec<u8>>, String> {
        client_part::credentials(self.controller.parts(), &self.controller.name)
    }
}

fn key_file(name: &Name) -> String {
    format!("{name}.key")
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
