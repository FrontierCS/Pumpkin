// Every check runs, and each problem is said once all have, as kubeadm's preflight gathers every
// checker's errors before it fails, and `brew doctor` each check's finding with its remedy:
// https://github.com/kubernetes/kubernetes/blob/8db047b9682a763d9110f321919afdd6e522fe72/cmd/kubeadm/app/preflight/checks.go#L71-L74
// https://github.com/Homebrew/brew/blob/3e47189a707c739ee1278a28a3b845f5834574e6/Library/Homebrew/cmd/doctor.rb#L58-L102

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

use aws::iam::{Allow, Filling};
use aws::{Cli, EcrHost, ParameterArn, Problem, Region};
use config::controller::Name;
use config::{ClientParts, Config, Execution, RemoteKind};
use host::settings::{self, Deployment, Host, Sent, Settings, Taken};
use host::{Source, parameter_value};
use instance::{Described, Instance, ProfileNamed};
use members::Members;
use voice::{Exit, say};

use crate::iam::{self, CHECK, Principal};
use crate::{ENVELOPES, controller_instances};

const NAMED: &str = "they";

const STAND_IN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

mod instance;
mod simulation;

pub fn check(settings: &ParameterArn) -> Result<Exit, String> {
    let cli = Cli::connect(settings.region().clone())?;
    let mut found = Found::default();
    let partition = settings.partition();
    let mut filling = Filling::new(partition, settings.region().as_str(), settings.account());
    filling.set(&iam::SETTINGS, settings.as_str().to_owned());
    let Read { config, deployment } = read(&cli, settings, &mut found.problems);
    let mut controller = None;
    if let Some(Deployment {
        name,
        members,
        modal_pull_role,
        release: _,
    }) = deployment
    {
        if let Some(role) = modal_pull_role {
            filling.set(&iam::MODAL_PULL_ROLE, role.as_str().to_owned());
        }
        match members {
            Source::Parameter(members) => {
                self::members(&members, &name, &mut found.problems);
                filling.set(&iam::MEMBERS, members.as_str().to_owned());
            }
            Source::File(path) => found.problems.push(Problem::new(
                format!("settings {settings}"),
                format!(
                    "their `[deployment] members` names the file {}, which a controller on EC2 \
                     doesn't read: name the members' SSM parameter, as deploy/aws writes it",
                    path.display()
                ),
            )),
        }
        controller = self::controller(&cli, settings.region(), &name, &mut found);
    }
    let mut principals = Vec::new();
    if let Some(Controller { id, role }) = controller {
        let arn = filling.arn("ec2", &format!("instance/{id}"));
        filling.set(&iam::CONTROLLER, arn);
        let allows = controller_allows(config.as_ref());
        principals.extend(role.map(|role| (Principal::Controller, role, allows)));
    }
    if let Some(config) = &config {
        providers(config, &mut filling, &mut found.problems);
    }
    let roles = [
        (Principal::Timer, &ec2::iam::TIMER_ROLE),
        (Principal::Sandbox, &ec2::iam::SANDBOX_ROLE),
        (Principal::ModalPull, &iam::MODAL_PULL_ROLE),
    ];
    for (principal, role) in roles {
        let arn = filling.get(role).map(str::to_owned);
        principals.extend(arn.map(|arn| (principal, arn, iam::allows(principal))));
    }
    simulation::allowed(&cli, &filling, &principals, &mut found);
    let Found {
        problems,
        unchecked,
    } = found;
    for problem in problems.iter().chain(&unchecked) {
        say(problem);
    }
    Ok(if problems.is_empty() {
        Exit::Success
    } else {
        Exit::Failure
    })
}

fn controller_allows(config: Option<&Config>) -> Vec<&'static Allow> {
    let providers = config
        .into_iter()
        .filter_map(|config| match &config.execution {
            Execution::Local { .. } => None,
            Execution::Remote { providers, .. } => Some(providers.by_name()),
        });
    let (mut runs_modal, mut uses_cache) = (false, false);
    for (_, kind) in providers.flatten() {
        match kind {
            RemoteKind::Ec2 { registry, .. } => {
                uses_cache |=
                    registry.cache.is_some() && EcrHost::parse(registry.address.host()).is_some();
            }
            RemoteKind::Modal { registry, .. }
                if EcrHost::parse(registry.address.host()).is_some() =>
            {
                runs_modal = true;
                uses_cache |= registry.cache.is_some();
            }
            RemoteKind::Modal { .. } => {}
        }
    }
    iam::controller(runs_modal, uses_cache)
}

fn providers(config: &Config, filling: &mut Filling, problems: &mut Vec<Problem>) {
    let Execution::Remote { providers, .. } = &config.execution else {
        return;
    };
    for (name, kind) in providers.by_name() {
        let found = match kind {
            RemoteKind::Ec2 { settings, registry } => {
                if let Some(cache) = &registry.cache
                    && let Some(ecr) = EcrHost::parse(registry.address.host())
                {
                    filling.set(&iam::CACHE_REPOSITORY, ecr.repository_arn(cache.as_str()));
                }
                ec2::envelope::fill(settings, registry, filling)
            }
            RemoteKind::Modal { settings, registry } => {
                if let Some(ecr) = EcrHost::parse(registry.address.host()) {
                    filling.set(
                        &iam::MODAL_REPOSITORY,
                        ecr.repository_arn(settings.images().repository.as_str()),
                    );
                    if let Some(cache) = &registry.cache {
                        filling.set(&iam::CACHE_REPOSITORY, ecr.repository_arn(cache.as_str()));
                    }
                }
                Vec::new()
            }
        };
        let named = found.into_iter();
        problems
            .extend(named.map(|problem| Problem::new(format_args!("provider `{name}`"), problem)));
    }
}

#[derive(Default)]
struct Found {
    problems: Vec<Problem>,
    unchecked: Vec<Problem>,
}

#[derive(Default)]
struct Read {
    config: Option<Config>,
    deployment: Option<Deployment>,
}

fn read(cli: &Cli, settings: &ParameterArn, problems: &mut Vec<Problem>) -> Read {
    let resource = format!("settings {settings}");
    let mut problem = |wrong: String| problems.push(Problem::new(&resource, wrong));
    let value = parameter_value(cli, &CHECK.settings, settings.as_str()).map_err(|error| {
        problem(format!(
            "reading them failed: {error}: name the parameter that deploy/aws outputs as \
             `settings_parameter_arn`, and check with credentials that `pumpkin-admin policy \
             check` allows"
        ));
    });
    let Ok(mut tables) =
        value.and_then(|value| settings::tables(&value, NAMED).map_err(&mut problem))
    else {
        return Read::default();
    };
    let envelopes = ENVELOPES;
    let deployment = settings::deployment(&mut tables.clone(), NAMED, envelopes);
    let deployment = deployment.map(|(_, deployment)| deployment);
    let taken = deployment
        .and_then(|deployment| Ok((deployment, settings::take(&mut tables, NAMED, envelopes)?)));
    let (deployment, Taken { envelope, drain: _ }) = match taken {
        Ok(taken) => taken,
        Err(error) => {
            problem(error);
            return Read::default();
        }
    };
    let parts = ClientParts::stand_ins(&tables);
    let configured = settings::configuration(
        Settings {
            tables,
            named: NAMED,
            envelope,
        },
        Host {
            private: Some(STAND_IN),
            public_ipv4: Ok(STAND_IN),
        },
        Sent {
            parts,
            credentials: BTreeMap::new(),
            upstreams: toml::Value::Table(toml::Table::new()),
        },
    );
    let config = match configured {
        Ok(text) => config::parse(Path::new(settings.as_str()), &text)
            .map_err(|error| problems.push(Problem::new("settings", error)))
            .ok(),
        Err(error) => {
            problems.push(Problem::new(&resource, error));
            None
        }
    };
    Read {
        config,
        deployment: Some(deployment),
    }
}

fn members(members: &ParameterArn, name: &Name, problems: &mut Vec<Problem>) {
    let resource = format!("members {members}");
    let list = Cli::connect(members.region().clone())
        .and_then(|cli| parameter_value(&cli, &CHECK.members, members.as_str()));
    let list = match list {
        Ok(list) => list,
        Err(error) => {
            problems.push(Problem::new(
                resource,
                format!(
                    "reading them failed: {error}: name the members' parameter of controller \
                     `{name}` in the settings' `[deployment] members`, as deploy/aws writes it, \
                     and check with credentials that `pumpkin-admin policy check` allows"
                ),
            ));
            return;
        }
    };
    if let Err(why) = Members::parse(&list) {
        problems.push(Problem::new(
            resource,
            format!("{why}, so the controller copies none of the keys until it is corrected"),
        ));
    }
}

struct Controller {
    id: String,
    role: Option<String>,
}

fn controller(cli: &Cli, region: &Region, name: &Name, found: &mut Found) -> Option<Controller> {
    let instance = match tagged(cli, region, name) {
        Ok(instance) => instance,
        Err(problem) => {
            found.problems.push(problem);
            return None;
        }
    };
    let profile = (instance.iam_instance_profile.as_ref()).map(|ProfileNamed { arn }| {
        let name = arn.rsplit_once('/').map_or(arn.as_str(), |(_, name)| name);
        cli.instance_profile(&CHECK.profile, name)
    });
    let described = Described { instance, profile };
    let resource = format!("controller `{name}`, {}", described.instance.id);
    (found.problems).extend(described.problems(&resource));
    (found.unchecked).extend(described.unchecked(&resource, &name.to_string()));
    let role = described.role().map(str::to_owned);
    let id = described.instance.id;
    Some(Controller { id, role })
}

fn tagged(cli: &Cli, region: &Region, name: &Name) -> Result<Instance, Problem> {
    let resource = format!("controller `{name}`");
    let filter = controller_instances::tagged(name.as_str());
    let instances: Vec<Instance> = controller_instances::instances(cli, &CHECK.instances, &filter)
        .map_err(|error| Problem::unread(&resource, "looking for its instance", error))?;
    let mut live: Vec<Instance> = (instances.into_iter())
        .filter(|instance| controller_instances::live(&instance.state.name))
        .collect();
    let tag = controller_instances::tag(name.as_str());
    let region = region.as_str();
    if live.len() > 1 {
        let ids: Vec<&str> = live.iter().map(|instance| instance.id.as_str()).collect();
        return Err(Problem::new(
            resource,
            format!(
                "the live instances {} in {region} each carry the tag {tag}, where `pumpkin` \
                 finds the controller as the one: terminate each but the one that deploy/aws \
                 made",
                ids.join(", ")
            ),
        ));
    }
    live.pop().ok_or_else(|| {
        Problem::new(
            resource,
            format!(
                "no live instance in {region} carries the tag {tag}: apply deploy/aws, whose \
                 controller carries it, with the `name` that the settings' `[deployment]` names"
            ),
        )
    })
}
