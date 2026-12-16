//! What a record's IR and `provider.json` say of a run's roles.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use schema::ir::{self, CompanionName, Gpu, GrantedRole};
use serde::Deserialize;
use serde_json::Value;

use super::progress::{Sandbox, places};
use super::{CallerName, Place};
use crate::TokenPrices;
use crate::read_error::{ReadError, read_optional};

/// What the IR and `provider.json` say of a run's roles: what the log's lines refer to by name.
#[derive(Default)]
pub(super) struct Roles {
    pub(super) agents: BTreeMap<CallerName, Agent>,
    pub(super) shared: BTreeMap<String, usize>,
    grants: BTreeMap<String, BTreeMap<String, Grant>>,
    pub(super) final_target: Option<String>,
    places: BTreeMap<String, Place>,
    gpus: BTreeMap<String, Gpu>,
    companions: BTreeMap<String, Vec<CompanionName>>,
    pub(super) deadline: Option<Duration>,
    startups: BTreeMap<Place, Duration>,
    pub(super) prices: BTreeMap<Place, f64>,
    pub(super) token_prices: BTreeMap<String, TokenPrices>,
}

impl Roles {
    pub(super) fn of(ir: Option<ir::Workflow>, provided: &Value) -> Self {
        let mut roles = Self {
            places: places(provided),
            token_prices: token_prices(provided),
            ..Self::default()
        };
        if let Some(ir) = ir {
            roles.deadline = Some(Duration::from_secs(ir.deadline_seconds.get()));
            roles.final_target = Some(ir.final_call.target.into());
            for (index, role) in ir.roles.into_iter().enumerate() {
                roles.add(index, role);
            }
        }
        let providers = provided["providers"].as_object().into_iter().flatten();
        for (provider, ready) in providers {
            let classes = ready["classes"].as_object().into_iter().flatten();
            for (class, offered) in classes {
                let place = Place {
                    provider: provider.clone(),
                    class: class.clone(),
                };
                if let Some(price) = offered["usd_per_hour"].as_f64() {
                    roles.prices.insert(place.clone(), price);
                }
                if let Some(seconds) = offered["startup_seconds"].as_u64() {
                    roles.startups.insert(place, Duration::from_secs(seconds));
                }
            }
        }
        roles
    }

    fn add(&mut self, index: usize, role: ir::Role) {
        let name = String::from(role.name);
        if let Some(gpu) = role.needs.gpu {
            self.gpus.insert(name.clone(), gpu);
        }
        self.add_grants(&name, &role.runtime);
        match role.runtime {
            ir::Runtime::Agent(agent) => {
                let routed = agent.egress.model.is_some();
                self.agents
                    .insert(CallerName::Agent(index), Agent { name, routed });
            }
            ir::Runtime::Target(target) => {
                if target.lifetime == Some(ir::TargetLifetime::WorkPhase) {
                    self.shared.insert(name, index);
                }
            }
            ir::Runtime::Runner(runner) => {
                let names = runner
                    .companions
                    .into_iter()
                    .map(|companion| companion.name);
                self.companions.insert(name, names.collect());
            }
        }
    }

    fn add_grants(&mut self, holder: &str, runtime: &ir::Runtime) {
        let mut grants = runtime.granted_roles().peekable();
        if grants.peek().is_none() {
            return;
        }
        let held = self.grants.entry(holder.to_owned()).or_default();
        for (name, destination) in grants {
            let grant = match destination {
                GrantedRole::Target(target) => Grant::Target(target.to_string()),
                GrantedRole::Runner(session) => Grant::Runner {
                    name: session.runner.to_string(),
                    limit: Duration::from_secs(session.instance_seconds.get()),
                },
            };
            held.insert(name.to_string(), grant);
        }
    }

    pub(super) fn grant(&self, holder: &str, name: &str) -> Option<&Grant> {
        self.grants.get(holder)?.get(name)
    }

    pub(super) fn agent_name(&self, caller: CallerName) -> Option<&str> {
        self.agents.get(&caller).map(|role| role.name.as_str())
    }

    pub(super) fn place(&self, sandbox: &mut Sandbox, role: &str) {
        let place = self.places.get(role);
        sandbox.place = place.cloned();
        sandbox.startup = place.and_then(|place| self.startups.get(place).copied());
        sandbox.needs = self.gpus.get(role).cloned();
        sandbox.companions = self.companions.get(role).cloned();
    }
}

fn token_prices(provided: &Value) -> BTreeMap<String, TokenPrices> {
    // `{"routes": {role: [{"models": {m: {"usd_per_mtok": t}}}]}}`.
    let entries = provided["routes"].as_object().into_iter().flatten();
    let entries = entries.flat_map(|(_, entries)| entries.as_array().into_iter().flatten());
    let models = entries.flat_map(|entry| entry["models"].as_object().into_iter().flatten());
    models
        .filter_map(|(model, served)| {
            let prices = TokenPrices::deserialize(&served["usd_per_mtok"]).ok()?;
            Some((model.clone(), prices))
        })
        .collect()
}

pub(super) struct Agent {
    pub(super) name: String,
    pub(super) routed: bool,
}

pub(super) enum Grant {
    Target(String),
    Runner { name: String, limit: Duration },
}

/// The IR in record `dir`'s `ir.json`, or `None` if it isn't written.
pub(crate) fn ir_in(dir: &Path) -> Result<Option<ir::Workflow>, ReadError> {
    let path = dir.join("ir.json");
    let Some(bytes) = read_optional(&path)? else {
        return Ok(None);
    };
    let ir = serde_json::from_slice(&bytes).map_err(|error| {
        ReadError::Form(format!(
            "{} holds an IR that this build doesn't read: {error}",
            path.display()
        ))
    })?;
    Ok(Some(ir))
}
