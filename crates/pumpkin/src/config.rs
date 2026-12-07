//! The machine's configuration, `pumpkin.toml`: [`Config`] for a machine whose runs go to its
//! own providers, or [`Client`] for one whose runs go to a controller.
//!
//! `pumpkin help config` is the home of what each key means and which are optional; this module
//! refuses any other key, and a file that mixes the two forms. A client's configuration names each
//! of its controllers in a table of its own, `[controllers.<name>]`, as cargo names each registry
//! in `[registries.<name>]` and takes one by `--registry`
//! ([config.md](https://github.com/rust-lang/cargo/blob/4bc8f24d3e899462e43621aab981f6383a370365/src/doc/src/reference/config.md#L870-L910)).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

mod unknown;

use engine::{BuildKitConfig, ContextName, RegistryConfig};
use gateway::GatewayAddress;
use route::{Headers, Key, Serving, UpstreamUrl};
use runtime::{Budgets, TokenPrices};
use schema::ir::{Api, ApiRoute, ModelName, ModelRoute, Name};
use schema::workflow::{ByRole, Workflow};
use serde::{Deserialize, Deserializer, Serialize, de};
use stdx::Context;
pub(crate) use unknown::remove_unknown;
use unknown::{known, tables};

pub(crate) enum Execution {
    LocalDocker {
        docker: Docker,
        provider: Name,
    },
    Remote {
        buildkit: BuildKitConfig,
        providers: Providers<RemoteKind>,
    },
}

pub(crate) struct Config {
    pub(crate) execution: Execution,
    pub(crate) gateway: Gateway,
    pub(crate) upstreams: Upstreams,
}

/// A machine whose runs go to a controller: the one of its `[controllers.<name>]` that a command
/// goes to, and the `[upstreams]` and that controller's `modal` that each job is sent.
pub(crate) struct Client {
    pub(crate) controller: Controller,
    pub(crate) upstreams: Upstreams,
    /// The file that it was read from.
    pub(crate) path: PathBuf,
}

enum Target {
    Machine(Config),
    Controllers(Controllers),
}

/// A client's configuration: each controller that it names, at least one, by its name.
struct Controllers {
    by_name: BTreeMap<crate::controller::Name, Controller>,
    upstreams: Upstreams,
    path: PathBuf,
}

// No table that a controller's settings hold has `deny_unknown_fields`. So a job can ignore a key
// of a newer envelope's (`remove_unknown`). A machine still refuses it (`target`).
#[derive(Deserialize)]
struct Tables {
    docker: Option<Docker>,
    buildkit: Option<BuildKitConfig>,
    registries: Option<BTreeMap<Name, RegistryConfig>>,
    providers: Option<BTreeMap<Name, RawKind>>,
    gateway: Option<Gateway>,
    #[serde(default)]
    upstreams: Upstreams,
    controllers: Option<BTreeMap<crate::controller::Name, ControllerTable>>,
}

/// A controller that a client names, `[controllers.<name>]`.
pub(crate) struct Controller {
    pub(crate) name: crate::controller::Name,
    pub(crate) find: Find,
    pub(crate) modal: Option<ClientModal>,
}

/// How a client finds its controller.
// The client names the server, as Coder's, Teleport's and GitLab's do:
// https://github.com/coder/coder/blob/3d58e6912a48f923e29a0739fbce5f8791ce0e53/cli/root.go#L62
// https://github.com/gravitational/teleport/blob/0c2973dbae77a1a19ebb8bb1d7f059659a674038/tool/tsh/tsh.go#L520
// https://gitlab.com/gitlab-org/omnibus-gitlab/-/blob/9b9a2e883910b2f996fd23f4845435e0cdc71550/doc/docker/README.md#L164-L186
#[derive(Clone)]
pub(crate) enum Find {
    /// By the tag of its EC2 instance in `region`, which a command starts if it is stopped, at
    /// the instance's address that `interface` names.
    Ec2 {
        region: aws::Region,
        interface: Interface,
    },
    /// At a fixed address, which no command starts.
    Address(crate::controller::Address),
}

/// Which of an EC2 controller's addresses a client reaches its `sshd` at, as `ssh_interface`
/// names it.
// Packer's Amazon plugin names the address it reaches an instance's `sshd` at by `ssh_interface`,
// with these among its values:
// https://github.com/hashicorp/packer-plugin-amazon/blob/de72fcb21cab5bb56f7e974da3342ae3a586d9c5/builder/common/run_config.go#L663-L687
// https://github.com/hashicorp/packer-plugin-amazon/blob/de72fcb21cab5bb56f7e974da3342ae3a586d9c5/builder/common/ssh.go#L42-L51
// Not Ray's or SkyPilot's `use_internal_ips`, a flag whose default is the public address, and
// which also picks the subnets that they launch in:
// https://github.com/ray-project/ray/blob/a83e55e30263dec80b7d803a8c503aad995f4130/python/ray/autoscaler/_private/aws/config.py#L473-L487
// https://github.com/skypilot-org/skypilot/blob/052914aaccb29a9a2364dd73654f2e61f0af42a0/sky/provision/aws/instance.py#L690-L691
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Interface {
    /// Its address in its subnet, which a machine in its VPC reaches.
    #[default]
    PrivateIp,
    /// The public IPv4 address that EC2 gives it at each start, which a machine elsewhere reaches
    /// from an address that `deploy/aws`'s `ssh_from` lists.
    PublicIp,
}

impl Interface {
    /// The address, as a message names it, such as `private address`.
    pub(crate) fn address(self) -> &'static str {
        match self {
            Self::PrivateIp => "private address",
            Self::PublicIp => "public address",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControllerTable {
    region: Option<aws::Region>,
    address: Option<crate::controller::Address>,
    ssh_interface: Option<Interface>,
    modal: Option<ClientModal>,
}

impl Controller {
    fn of(name: crate::controller::Name, table: ControllerTable) -> Result<Self, String> {
        let ControllerTable {
            region,
            address,
            ssh_interface,
            modal,
        } = table;
        let find = match (region, address, ssh_interface) {
            (Some(region), None, interface) => Find::Ec2 {
                region,
                interface: interface.unwrap_or_default(),
            },
            (None, Some(address), None) => Find::Address(address),
            (None, Some(_), Some(_)) => {
                return Err(format!(
                    "`[controllers.{name}]` names `ssh_interface` beside `address`, but only a \
                     controller that deploy/aws made has addresses to choose from: remove \
                     `ssh_interface`"
                ));
            }
            (Some(_), Some(_), _) | (None, None, _) => {
                return Err(format!(
                    "`[controllers.{name}]` names both or neither of `region` and `address`: name \
                     the `region` of a controller that deploy/aws made, or the `address` of one \
                     elsewhere"
                ));
            }
        };
        // A job gives Modal's sandboxes the address they dial from the instance's metadata, which
        // only an EC2 controller has.
        if let (Find::Address(_), Some(_)) = (&find, &modal) {
            return Err(format!(
                "`[controllers.{name}]` names `modal` beside `address`, but a Modal provider needs \
                 a controller that deploy/aws made: remove `[controllers.{name}.modal]`"
            ));
        }
        Ok(Self { name, find, modal })
    }
}

/// The Modal provider of a client's jobs. A job completes it with `images`, which the
/// controller's settings give, and `dials_from` ([`crate::job`]).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClientModal {
    profile: String,
    classes: BTreeMap<Name, modal::SandboxClass>,
}

/// What a client sends of its configuration with each job, which the job reads: its name for the
/// controller, which the job's refusals name, its upstreams, each with its key in a file of its own
/// beside this, named by [`key_file`], and its Modal provider's `profile` and `classes`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sent {
    pub(crate) controller: crate::controller::Name,
    #[serde(default)]
    pub(crate) upstreams: Upstreams,
    pub(crate) modal: Option<SentModal>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SentModal {
    profile: String,
    classes: BTreeMap<Name, modal::SandboxClass>,
}

// Without `deny_unknown_fields`, as `Tables`.
#[derive(Deserialize)]
pub(crate) struct Docker {
    pub(crate) context: ContextName,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawKind {
    Docker(Empty),
    Ec2(ec2::Settings),
    Modal(modal::Settings),
}

pub(crate) enum RemoteKind {
    Ec2 {
        settings: ec2::Settings,
        registry: RegistryConfig,
    },
    Modal {
        settings: modal::Settings,
        registry: RegistryConfig,
    },
}

// Without `deny_unknown_fields`, as `Tables`.
#[derive(Deserialize)]
#[serde(expecting = "an empty table, as the provider's kind takes no settings")]
pub(crate) struct Empty {}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Gateway {
    #[serde(default, deserialize_with = "address")]
    pub(crate) private: Option<GatewayAddress>,
}

pub(crate) struct Providers<T>(BTreeMap<Name, T>);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Upstreams(BTreeMap<Name, Upstream>);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Upstream {
    #[serde(deserialize_with = "base")]
    url: String,
    // The configuration names a key by its file, and holds none, so that it can be shown and kept
    // whole.
    key_file: PathBuf,
    models: Vec<Model>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    name: ModelName,
    upstream_name: ModelName,
    #[serde(skip_serializing_if = "Option::is_none")]
    usd_per_mtok: Option<TokenPrices>,
}

impl Execution {
    fn local_docker(
        docker: Docker,
        raw: BTreeMap<Name, RawKind>,
        has_registries: bool,
    ) -> Result<Self, String> {
        let mut docker_names: Vec<Name> = Vec::new();
        let mut remote_names: Vec<(Name, &'static str)> = Vec::new();
        for (name, kind) in raw {
            match kind {
                RawKind::Docker(Empty {}) => docker_names.push(name),
                RawKind::Ec2(_) => remote_names.push((name, "ec2")),
                RawKind::Modal(_) => remote_names.push((name, "modal")),
            }
        }
        check_local_docker_providers(&docker_names, &remote_names)?;
        if has_registries {
            return Err(
                "`[registries]` can't be used with `[docker]`: remove `[registries]`, or use \
                 `[buildkit]` with remote providers (`ec2` and `modal`)"
                    .to_owned(),
            );
        }
        let Some(provider) = docker_names.into_iter().next() else {
            return Err(
                "`[providers]` names no provider: name one in `[providers.<name>.docker]`"
                    .to_owned(),
            );
        };
        Ok(Self::LocalDocker { docker, provider })
    }

    fn remote(
        buildkit: BuildKitConfig,
        raw: BTreeMap<Name, RawKind>,
        registries: &BTreeMap<Name, RegistryConfig>,
    ) -> Result<Self, String> {
        enum RemoteRaw {
            Ec2(ec2::Settings),
            Modal(modal::Settings),
        }
        let mut docker_quoted = Vec::new();
        let mut remote_raw = Vec::new();
        for (name, kind) in raw {
            match kind {
                RawKind::Docker(Empty {}) => docker_quoted.push(format!("`{name}`")),
                RawKind::Ec2(settings) => remote_raw.push((name, RemoteRaw::Ec2(settings))),
                RawKind::Modal(settings) => remote_raw.push((name, RemoteRaw::Modal(settings))),
            }
        }
        match docker_quoted.as_slice() {
            [] => {}
            [local] => {
                return Err(format!(
                    "provider {local} is of kind `docker`, which needs `[docker]`, not \
                     `[buildkit]`: use `[docker]` for local Docker sandboxes, or remove {local}"
                ));
            }
            [others @ .., last] => {
                return Err(format!(
                    "providers {} and {last} are of kind `docker`, which needs `[docker]`, not \
                     `[buildkit]`: use `[docker]` for local Docker sandboxes, or remove them",
                    others.join(", ")
                ));
            }
        }
        if remote_raw.is_empty() {
            return Err(
                "`[providers]` names no provider: name one of kind `ec2` or `modal` in \
                 `[providers.<name>.<kind>]`"
                    .to_owned(),
            );
        }
        let mut remote_providers = BTreeMap::new();
        let mut used_registries = BTreeSet::new();
        for (name, kind) in remote_raw {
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

fn check_local_docker_providers(
    docker_names: &[Name],
    remote_names: &[(Name, &'static str)],
) -> Result<(), String> {
    let docker_quoted: Vec<String> = docker_names.iter().map(|n| format!("`{n}`")).collect();
    // Each would be the machine's one engine, under another name, and would list the others'
    // sandboxes of a run as its own.
    if let Some((last, others)) = docker_quoted.split_last()
        && !others.is_empty()
    {
        return Err(format!(
            "providers {} and {last} are each of kind `docker`, so each would be the machine's \
             one Docker engine, `[docker]`'s: keep one of them",
            others.join(", ")
        ));
    }
    let remote_quoted: Vec<String> = remote_names
        .iter()
        .map(|(name, _)| format!("`{name}`"))
        .collect();
    if let [local] = docker_quoted.as_slice()
        && !remote_quoted.is_empty()
    {
        return Err(format!(
            "provider {local} is of kind `docker`, beside {}: a machine runs its roles either on \
             its own engine with `[docker]` or on remote providers (`ec2` and `modal`) with \
             `[buildkit]`, so keep {local} alone, or remove it and use `[buildkit]`",
            remote_quoted.join(" and ")
        ));
    }
    match remote_names {
        [] => Ok(()),
        [(name, kind)] => Err(format!(
            "provider `{name}` is of kind `{kind}`, which requires `[buildkit]`, not `[docker]`: \
             replace `[docker]` with `[buildkit]` for remote providers (`ec2` and `modal`), or \
             use a `docker` provider"
        )),
        _ => match remote_quoted.as_slice() {
            [others @ .., last] => Err(format!(
                "providers {} and {last} are remote providers (`ec2` and `modal`), which require \
                 `[buildkit]`, not `[docker]`: replace `[docker]` with `[buildkit]`, or use a \
                 `docker` provider",
                others.join(", ")
            )),
            [] => Ok(()),
        },
    }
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
    pub(crate) fn by_name(&self) -> &BTreeMap<Name, T> {
        &self.0
    }

    pub(crate) fn get(&self, name: &Name) -> Option<&T> {
        self.0.get(name)
    }
}

/// What the model routes of a workflow get of a configuration's upstreams.
pub(crate) struct Models {
    /// The upstream for each entry of each role's route, in the route's order.
    pub(crate) servings: ByRole<Vec<Serving>>,
    pub(crate) budgets: Budgets,
    pub(crate) prices: BTreeMap<ModelName, TokenPrices>,
}

impl Upstreams {
    /// What the model routes of `workflow` get of these upstreams. Fails unless an upstream
    /// serves every model of each entry of each role's route, and prices every kind of token of
    /// each model that a budget counts.
    pub(crate) fn models(&self, workflow: &Workflow) -> Result<Models, String> {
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

    /// The upstream for each entry of `route`, in its order: the one that serves every model the
    /// entry allows. Fails if there is none.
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

    /// The key files that arrive with a job, in upstream order.
    pub(crate) fn key_files(&self) -> impl ExactSizeIterator<Item = String> {
        self.0.keys().map(key_file)
    }

    /// Points each upstream's `key_file` at its key in `dir`, where a client sends it with a job.
    pub(crate) fn keys_in(&mut self, dir: &Path) {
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
        // At most one does: each model is listed once, and an entry allows one at least.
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
    // The path added would end up within a query or a fragment. The URL itself isn't repeated, as
    // `UpstreamUrl` doesn't repeat it, since it may name a user's credential.
    if url.contains(['?', '#']) {
        return Err(de::Error::custom(
            "the upstream's URL has a query or a fragment: name the API's base URL alone, below \
             which the route reaches each API's endpoint",
        ));
    }
    let base = url.strip_suffix('/').unwrap_or(&url).to_owned();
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

/// The machine's configuration in the file at `path`. Fails, naming the file, if it isn't one, as
/// when it names `[controllers]`.
pub(crate) fn read(path: &Path) -> Result<Config, String> {
    parse(path, &text(path)?)
}

fn text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| {
        format!(
            "the configuration {} can't be read ({error}): write one there, as \
             `pumpkin help config` says, or name another file with `--config`",
            path.display()
        )
    })
}

pub(crate) struct ForCheck {
    pub(crate) upstreams: Upstreams,
    /// Only a machine configuration has these settings. A controller assembles them for each job.
    pub(crate) local: Option<(Execution, Gateway)>,
}

pub(crate) fn for_check(path: &Path) -> Result<ForCheck, String> {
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

/// The machine's configuration that `text`, the file at `path`, holds, failing as [`read`] does.
pub(crate) fn parse(path: &Path, text: &str) -> Result<Config, String> {
    match target(path, text)? {
        Target::Machine(config) => Ok(config),
        Target::Controllers(_) => Err(format!(
            "{}: it names `[controllers]`, and so no local providers of this machine's: name a \
             configuration with `[docker]` or `[buildkit]` with `--config`",
            path.display()
        )),
    }
}

/// The client's configuration at `config`, or at the default path, with the controller that
/// `controller` names, or the one it names if it names one alone. `None` for a machine whose runs
/// don't go to a controller: the file can't be read, or names no `[controllers]`, and `controller`
/// is `None`. Fails, naming the file, if it names `[controllers]` but isn't a client's
/// configuration, if it names several and `controller` is `None`, or if it names none that
/// `controller` names.
pub(crate) fn client(
    config: Option<&str>,
    controller: Option<&crate::controller::Name>,
) -> Result<Option<Client>, String> {
    let path = match (config, controller) {
        (Some(config), _) => PathBuf::from(config),
        (None, Some(_)) => crate::default_config()?,
        // Without `HOME` there is no default one to send runs anywhere.
        (None, None) => match crate::default_config() {
            Ok(path) => path,
            Err(_) => return Ok(None),
        },
    };
    let text = match (fs::read_to_string(&path), controller) {
        (Ok(text), _) => text,
        (Err(error), Some(name)) => {
            return Err(format!(
                "the configuration {} can't be read ({error}): write one there that names \
                 `[controllers.{name}]`, as `pumpkin help config` says",
                path.display()
            ));
        }
        // What can't be read is left to the command that reads it, which says why.
        (Err(_), None) => return Ok(None),
    };
    let target = match target(&path, &text) {
        Ok(target) => target,
        Err(error) => {
            let raw = toml::from_str::<toml::Table>(&text);
            let named = |raw: &toml::Table| {
                ["controllers", "controller"]
                    .iter()
                    .any(|key| raw.contains_key(*key))
            };
            if controller.is_some() || raw.is_ok_and(|raw| named(&raw)) {
                return Err(error);
            }
            return Ok(None);
        }
    };
    match (target, controller) {
        (Target::Controllers(controllers), named) => chosen(controllers, named).map(Some),
        (Target::Machine(_), None) => Ok(None),
        (Target::Machine(_), Some(name)) => Err(format!(
            "{}: it names no `[controllers]`, so no controller `{name}`, as its runs go to its own \
             providers: leave out `--controller`, or name `[controllers.{name}]` there",
            path.display()
        )),
    }
}

/// The client of the controller of `controllers` that `name` names, or of its one controller
/// without a name. Fails, listing the names, if it names several and `name` is `None`, or none
/// that `name` names.
// As kubectl and docker take a context by `--context`. With several and no flag, no default is
// guessed, and no variable of the environment names one.
// https://github.com/kubernetes/cli-runtime/blob/e328bc3797cf67493003ce68c56c98d405cc63e4/pkg/genericclioptions/config_flags.go#L418
// https://github.com/docker/cli/blob/7287ab389066e1e8eefa94e240d013fd93d37ea0/cli/flags/common.go#L74-L75
fn chosen(
    controllers: Controllers,
    name: Option<&crate::controller::Name>,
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
    })
}

fn target(path: &Path, text: &str) -> Result<Target, String> {
    // `toml` ends its message, which quotes the line, with a newline of its own.
    let shown = |error: toml::de::Error| error.to_string().trim_end().to_owned();
    let parsed = toml::Deserializer::parse(text).and_then(tables);
    let (
        Tables {
            docker,
            buildkit,
            registries,
            providers,
            gateway,
            mut upstreams,
            controllers,
        },
        unknown,
    ) = parsed.map_err(shown).context(path.display())?;
    known(path, text, &unknown)?;
    unique(&upstreams).context(path.display())?;
    // Below the file's directory, rather than the working directory or `HOME`, so that a
    // configuration and its keys move together, and no variable of the environment changes which
    // file a key is in. A file that was read has a parent: `""` for a bare file name.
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
                ("`[docker]`", docker.is_some()),
                ("`[buildkit]`", buildkit.is_some()),
                ("`[registries]`", registries.is_some()),
                ("`[providers]`", providers.is_some()),
                ("`[gateway]`", gateway.is_some()),
            ],
        );
    }
    let execution = execution_of(path, docker, buildkit, registries, providers)?;
    Ok(Target::Machine(Config {
        execution,
        gateway: gateway.unwrap_or_default(),
        upstreams,
    }))
}

fn execution_of(
    path: &Path,
    docker: Option<Docker>,
    buildkit: Option<BuildKitConfig>,
    registries: Option<BTreeMap<Name, RegistryConfig>>,
    providers: Option<BTreeMap<Name, RawKind>>,
) -> Result<Execution, String> {
    let missing_providers = || {
        format!(
            "{}: `[providers.<name>.<kind>]` is missing: name it, or `[controllers.<name>]`, as \
             `pumpkin help config` says",
            path.display()
        )
    };
    match (docker, buildkit) {
        (Some(docker), None) => {
            let providers = providers.ok_or_else(missing_providers)?;
            Execution::local_docker(docker, providers, registries.is_some()).context(path.display())
        }
        (None, Some(buildkit)) => {
            let providers = providers.ok_or_else(missing_providers)?;
            let registries = registries.unwrap_or_default();
            Execution::remote(buildkit, providers, &registries).context(path.display())
        }
        (Some(_), Some(_)) => Err(format!(
            "{}: it names both `[docker]` and `[buildkit]`: keep `[docker]` or `[buildkit]`, not \
             both",
            path.display()
        )),
        (None, None) => Err(format!(
            "{}: neither `[docker]` nor `[buildkit]` is named: name `[docker]`, `[buildkit]`, or \
             `[controllers.<name>]`, as `pumpkin help config` says",
            path.display()
        )),
    }
}

fn controllers_target(
    path: &Path,
    controllers: BTreeMap<crate::controller::Name, ControllerTable>,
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
            "{}: `[controllers]` names no controller: name each in `[controllers.<name>]`, as \
             `pumpkin help config` says",
            path.display()
        ));
    }
    let controllers = (controllers.into_iter())
        .map(|(name, table)| Ok((name.clone(), Controller::of(name, table)?)))
        .collect::<Result<_, String>>()
        .context(path.display())?;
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
    /// What a job is sent of this configuration and the source of each key in upstream order.
    pub(crate) fn sent(&self) -> (Sent, Vec<PathBuf>) {
        let mut upstreams = self.upstreams.clone();
        let mut keys = Vec::new();
        for (name, upstream) in &mut upstreams.0 {
            keys.push(std::mem::replace(
                &mut upstream.key_file,
                key_file(name).into(),
            ));
        }
        let modal = (self.controller.modal.as_ref()).map(|modal| {
            let ClientModal { profile, classes } = modal;
            SentModal {
                profile: profile.clone(),
                classes: classes.clone(),
            }
        });
        let controller = self.controller.name.clone();
        let sent = Sent {
            controller,
            upstreams,
            modal,
        };
        (sent, keys)
    }

    /// The contents of Modal's configuration file, `~/.modal.toml`. `None` if the controller has
    /// no `modal` or the file doesn't exist.
    pub(crate) fn modal_file(&self) -> Result<Option<Vec<u8>>, String> {
        if self.controller.modal.is_none() {
            return Ok(None);
        }
        let name = &self.controller.name;
        let path =
            crate::home(&format!("remove `[controllers.{name}.modal]`"))?.join(".modal.toml");
        if !path.try_exists().context(path.display())? {
            return Ok(None);
        }
        let read = fs::read(&path).map_err(|error| {
            format!(
                "Modal's configuration file {} can't be read ({error}): let this user read it",
                path.display()
            )
        })?;
        Ok(Some(read))
    }
}

/// The name of the file that a job is sent the key of upstream `name` in.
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
