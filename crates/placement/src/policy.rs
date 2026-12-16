use std::collections::BTreeSet;
use std::num::NonZeroU64;

use schema::ir::{AssetPath, CpuFlag, Gpu, Name};
use schema::workflow::{Offers, Resources, Sandbox};

/// How a provider can satisfy a role that fits none of its classes.
#[derive(Clone, Copy)]
pub enum Classes {
    /// Advice for increasing the host's CPU or memory.
    Fixed(&'static str),
    /// Checks whether the operator can add a class for this role and companion count.
    Configurable(fn(&Sandbox, usize) -> bool),
}

/// A provider's companion capacity and the explanation used when a request exceeds it.
#[derive(Clone, Copy)]
pub struct CompanionLimit {
    pub capacity: fn(Resources) -> usize,
    pub explain: fn(Resources, usize) -> String,
}

impl CompanionLimit {
    pub(crate) fn exceeded(self, resources: Resources, declared: usize) -> Option<usize> {
        let held = (self.capacity)(resources);
        (declared > held).then_some(held)
    }
}

type AssetCheck = fn(&AssetPath) -> Result<(), String>;
type ResourceCheck = fn(Resources, Option<&Gpu>) -> Result<(), &'static str>;

/// Provider-wide restrictions in addition to each class's offers.
#[derive(Clone, Copy)]
pub struct Policy {
    pub classes: Classes,
    /// Whether the provider can enforce these exact CPU and memory limits with this GPU.
    pub resources: Option<ResourceCheck>,
    pub companions: Option<CompanionLimit>,
    pub asset_path: Option<AssetCheck>,
}

impl Policy {
    pub(crate) fn supports(
        self,
        resources: Resources,
        gpu: Option<&Gpu>,
        companions: usize,
    ) -> bool {
        self.resources
            .is_none_or(|check| check(resources, gpu).is_ok())
            && self
                .companions
                .is_none_or(|limit| limit.exceeded(resources, companions).is_none())
    }
}

/// The host properties known before the provider measures its capacity. A host offers no GPU and
/// states no CPU model.
pub struct Host {
    pub class: Name,
    pub policy: Policy,
    pub companions: bool,
    pub assets: bool,
    /// Whether the host can give a trusted role's access; see [`Offers::trusted`].
    pub trusted: bool,
}

impl Host {
    pub fn offers(
        &self,
        cpu_millis: NonZeroU64,
        memory_bytes: NonZeroU64,
        cpu_features: BTreeSet<CpuFlag>,
    ) -> Offers {
        Offers {
            cpu_millis,
            memory_bytes,
            gpu: None,
            cpu_features,
            cpu_model: None,
            companions: self.companions,
            assets: self.assets,
            trusted: self.trusted,
        }
    }
}
