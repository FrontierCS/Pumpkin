//! Assign each workflow role to the smallest sandbox class it fits.

use std::collections::{BTreeMap, BTreeSet};

use schema::ir::{JsonPointer, Name};
use schema::words;
use schema::workflow::{At, Class, Offers, ParseError, ParseErrors, Sandbox, Workflow};

mod misfit;
mod placed;
mod policy;

pub use placed::{ByProvider, Placed, Placement, place};
pub use policy::{Host, Policy};

pub struct Offer<'a> {
    pub classes: &'a BTreeMap<Name, Class>,
    pub policy: Policy,
}

impl Host {
    /// Checks the class before its CPU, memory and CPU flags have been measured.
    pub fn check(&self, workflow: &Workflow, provider: &Name) -> Result<(), ParseErrors> {
        let candidates = [(
            Candidate {
                provider,
                class: &self.class,
                policy: self.policy,
            },
            self,
        )];
        workflow
            .check_roles(|(role, sandbox)| {
                select(
                    sandbox,
                    workflow.companions(role).len(),
                    &candidates,
                    &[(provider, self.policy)],
                )
                .map(drop)
            })
            .map(drop)
    }
}

struct Candidate<'a> {
    provider: &'a Name,
    class: &'a Name,
    policy: Policy,
}

impl Candidate<'_> {
    fn name(&self) -> String {
        format!("`{}/{}`", self.provider, self.class)
    }
}

#[derive(Clone, Copy)]
enum Facts<'a> {
    Declared(&'a Offers),
    Unmeasured(&'a Host),
}

impl<'a> From<&'a Class> for Facts<'a> {
    fn from(class: &'a Class) -> Self {
        Self::Declared(&class.offers)
    }
}

impl<'a> From<&'a Host> for Facts<'a> {
    fn from(host: &'a Host) -> Self {
        Self::Unmeasured(host)
    }
}

struct Rejected<'a> {
    candidate: &'a Candidate<'a>,
    unmet: Vec<misfit::Need<'a>>,
    features: Vec<Feature>,
}

fn select<'a, T>(
    sandbox: &Sandbox,
    companions: usize,
    candidates: &'a [(Candidate<'a>, T)],
    policies: &[(&Name, Policy)],
) -> Result<&'a (Candidate<'a>, T), Box<ParseError>>
where
    T: Copy + Into<Facts<'a>>,
{
    let mut rejected = Vec::new();
    for entry @ (candidate, offer) in candidates {
        let facts = (*offer).into();
        let unmet = misfit::unmet(&sandbox.needs, facts);
        let features = features(sandbox, companions, facts);
        if unmet.is_empty() && features.is_empty() {
            return Ok(entry);
        }
        rejected.push(Rejected {
            candidate,
            unmet,
            features,
        });
    }
    // Keep error messages in name order even when class sizes change.
    rejected.sort_by_key(|r| (r.candidate.provider, r.candidate.class));
    Err(Box::new(refusal(sandbox, companions, rejected, policies)))
}

enum Feature {
    NoCompanions,
    Assets,
}

impl Feature {
    fn reason(&self) -> String {
        match self {
            Self::NoCompanions => "holds no companions".to_owned(),
            Self::Assets => "holds no assets".to_owned(),
        }
    }

    fn at(&self, sandbox: &Sandbox, companions: usize) -> (JsonPointer, String) {
        let at = sandbox.at();
        match self {
            Self::NoCompanions => (
                at.token("runtime").token("runner").token("companions"),
                words::counted(companions, "companion"),
            ),
            Self::Assets => {
                let paths: Vec<_> = sandbox
                    .assets
                    .iter()
                    .map(|a| format!("`{}`", a.path))
                    .collect();
                let label = format!(
                    "{} at {}",
                    words::counted(paths.len(), "asset"),
                    paths.join(", ")
                );
                (at.token("assets"), label)
            }
        }
    }
}

fn features(sandbox: &Sandbox, companions: usize, facts: Facts<'_>) -> Vec<Feature> {
    let (holds_companions, holds_assets) = match facts {
        Facts::Declared(offers) => (offers.companions, offers.assets),
        Facts::Unmeasured(host) => (host.companions, host.assets),
    };
    let mut missing = Vec::new();
    if companions > 0 && !holds_companions {
        missing.push(Feature::NoCompanions);
    }
    if !sandbox.assets.is_empty() && !holds_assets {
        missing.push(Feature::Assets);
    }
    missing
}

fn refusal(
    sandbox: &Sandbox,
    companions: usize,
    rejected: Vec<Rejected<'_>>,
    policies: &[(&Name, Policy)],
) -> ParseError {
    let needs = &sandbox.needs;
    let fitting: Vec<_> = rejected.iter().filter(|r| r.unmet.is_empty()).collect();
    let mut help = change_features(&fitting);
    help.extend(add_class(sandbox, companions, policies));
    help.extend(misfit::changes(sandbox, &rejected));
    if help.is_empty()
        || policies
            .iter()
            .all(|(_, policy)| matches!(policy, Policy::Fixed(_)))
    {
        help.push(
            "use a configuration with a provider that meets the role's requirements".to_owned(),
        );
    }
    let closest = fitting.iter().min_by_key(|r| r.features.len());
    let (at, label) = closest.and_then(|r| r.features.first()).map_or_else(
        || (sandbox.at().token("needs"), misfit::stated(needs)),
        |feature| feature.at(sandbox, companions),
    );
    let mut why = Vec::new();
    if rejected.is_empty() {
        why.push("no class is offered".to_owned());
    }
    for r in rejected {
        let hardware = r.unmet.iter().map(|need| need.offered(needs));
        let features = r.features.iter().map(Feature::reason);
        let missing: Vec<String> = hardware.chain(features).collect();
        why.push(format!("{}: {}", r.candidate.name(), missing.join(", ")));
    }
    ParseError {
        at: At {
            ir: at,
            source: None,
        },
        message: format!("role `{}` fits no class of sandbox", sandbox.name),
        label: Some(label),
        why,
        help,
    }
}

fn change_features(fitting: &[&Rejected<'_>]) -> Vec<String> {
    let mut help = Vec::new();
    // Suggest dropping a feature only if that alone would let the role fit.
    let alone = (fitting.iter()).filter(|r| matches!(r.features[..], [Feature::NoCompanions]));
    let alone: Vec<_> = alone.map(|r| r.candidate).collect();
    if !alone.is_empty() {
        help.push("declare no companions".to_owned());
    }
    let configurable = alone
        .iter()
        .filter(|candidate| matches!(candidate.policy, Policy::Configurable));
    let providers: BTreeSet<&Name> = configurable.map(|candidate| candidate.provider).collect();
    help.extend(providers.iter().map(|provider| {
        format!("set `companions = true` for provider `{provider}`, if its program can start them")
    }));
    if (fitting.iter()).any(|r| matches!(r.features.as_slice(), [Feature::Assets])) {
        help.push("declare no assets".to_owned());
    }
    help
}

fn add_class(sandbox: &Sandbox, companions: usize, policies: &[(&Name, Policy)]) -> Option<String> {
    let names: Vec<_> = policies
        .iter()
        .filter(|(_, policy)| matches!(policy, Policy::Configurable))
        .map(|(name, _)| format!("`{name}`"))
        .collect();
    if names.is_empty() {
        return None;
    }
    let where_to = if names.len() == policies.len() {
        String::new()
    } else {
        format!(" on {}", names.join(" or "))
    };
    let mut features = Vec::new();
    if companions > 0 {
        features.push(words::counted(companions, "companion"));
    }
    if !sandbox.assets.is_empty() {
        features.push("the role's assets".to_owned());
    }
    let holding = if features.is_empty() {
        String::new()
    } else {
        format!(" that holds {}", features.join(" and "))
    };
    Some(format!(
        "add a class{where_to}{holding} with {}",
        misfit::wanted(&sandbox.needs)
    ))
}
