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

type AssetCheck = fn(&AssetPath) -> Result<(), String>;
type ResourceCheck = fn(Resources, Option<&Gpu>) -> Result<(), &'static str>;

/// Provider-wide restrictions in addition to each class's offers.
#[derive(Clone, Copy)]
pub struct Policy {
    pub classes: Classes,
    /// Whether the provider can enforce these exact CPU and memory limits for a role that needs
    /// this GPU.
    pub resources: Option<ResourceCheck>,
    pub companions: Option<CompanionLimit>,
    pub asset_path: Option<AssetCheck>,
}

/// The host properties known before the provider measures its capacity. A host offers no GPU and
/// states no CPU model.
pub struct Host {
    pub class: Name,
    pub policy: Policy,
    pub companions: bool,
    pub assets: bool,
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
        }
    }
}
