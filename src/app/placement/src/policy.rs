use std::collections::BTreeSet;
use std::num::NonZeroU64;

use schema::ir::{CpuFlag, Name};
use schema::workflow::Offers;

/// How a provider can satisfy a role that fits none of its classes.
#[derive(Clone, Copy)]
pub enum Policy {
    /// Advice for increasing the host's CPU or memory.
    Fixed(&'static str),
    /// The operator can add a class for any role.
    Configurable,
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
