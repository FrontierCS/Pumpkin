use std::collections::BTreeSet;
use std::num::NonZeroU64;

use schema::ir::{AssetPath, CpuFlag, CpuModel, Gpu, Name};
use schema::workflow::{Needs, Offers, Resources, Sandbox};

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

/// Provider-wide restrictions in addition to each class's offers.
#[derive(Clone, Copy)]
pub struct Policy {
    pub classes: Classes,
    pub companions: Option<CompanionLimit>,
    pub asset_path: Option<AssetCheck>,
}

impl Policy {
    pub(crate) fn holds_companions(self, needs: &Needs, declared: usize) -> bool {
        declared == 0
            || self
                .companions
                .is_none_or(|limit| limit.exceeded(needs.resources(), declared).is_none())
    }
}

/// The host properties known before the provider measures its capacity.
pub struct Host {
    pub class: Name,
    pub policy: Policy,
    pub gpu: Option<Gpu>,
    pub cpu_model: Option<CpuModel>,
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
            gpu: self.gpu.clone(),
            cpu_features,
            cpu_model: self.cpu_model.clone(),
            companions: self.companions,
            assets: self.assets,
        }
    }
}
