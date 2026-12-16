//! The Modal provider: a sandbox for a role as a sandbox in a Modal workspace.
//!
//! A role's image reaches Modal as Modal imports it from an OCI registry (`Images`), using an
//! optional Modal secret for private registries. The provider keeps to a run's own sandboxes by
//! the tag that carries its run.
//!
//! The provider reaches Modal only through its helper (`helper`), a Python program on Modal's
//! SDK, run once for each call, which reaches the workspace with the profile's token, from Modal's
//! own configuration file.
//!
//! # Settings
//!
//! Only deserialization makes [`Settings`], from a table such as this, in TOML:
//!
//! ```toml
//! profile = "pumpkin"
//! images.registry = "aws"
//! images.repository = "pumpkin/roles"
//! images.secret = "pumpkin-registry"
//! dials_from = "203.0.113.7"
//! classes.cpu = { cpu_millis = 2000, memory_bytes = 4294967296, startup_seconds = 600 }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;

use schema::ir::{self, GpuModel, Name};
use schema::workflow::{Class, Offers, UsdPerHour};
use serde::{Deserialize, Serialize};

use crate::helper::{ConfigFile, Helper, Profile, Script};

#[cfg(all(target_os = "linux", feature = "live"))]
mod assets;
mod create;
mod helper;
#[cfg(all(target_os = "linux", feature = "live"))]
mod images;
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
mod sandboxes;

pub use helper::Environment;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use linux::{Images, Modal, Report, SecretName};

/// The provider's settings, in a table such as [the crate's](crate#settings).
// Without `deny_unknown_fields`, so that a reader of settings may ignore a key that a later
// version adds. A reader that refuses such a key finds it through `serde_ignored`.
#[derive(Debug, Deserialize)]
pub struct Settings {
    profile: Profile,
    /// Modal's configuration file that holds the profile, if not Modal's own default,
    /// `~/.modal.toml`.
    config: Option<ConfigFile>,
    #[cfg(all(target_os = "linux", feature = "live"))]
    images: Images,
    /// The public IPv4 address of this machine's that its connections to Modal come from, from
    /// which alone a sandbox's tunnel takes them.
    dials_from: Ipv4Addr,
    classes: BTreeMap<Name, SandboxClass>,
}

pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, _| {
        sandbox.needs.cpu_features.is_empty() && sandbox.needs.cpu_model.is_none()
    }),
    resources: Some(create::resources),
    companions: Some(create::COMPANIONS),
    asset_path: Some(create::asset_held),
};

impl Settings {
    /// Describe calls to the helper without accessing the filesystem or the workspace.
    pub fn commands(&self, script: &Path, dir: &Path, environment: Environment) -> Commands {
        self.bind(Helper {
            script: Script::new(self, script, dir, None),
            environment,
        })
    }

    fn bind(&self, helper: Helper) -> Commands {
        Commands {
            helper,
            dials_from: self.dials_from,
            classes: self.classes.clone(),
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub fn images(&self) -> &Images {
        &self.images
    }

    pub fn classes(&self) -> BTreeMap<Name, Class> {
        let classes = self.classes.iter();
        classes
            .map(|(name, sandbox)| (name.clone(), sandbox.class.clone()))
            .collect()
    }
}

/// A class of sandbox as its table holds it: its GPU, if any, as Modal takes it and as
/// `nvidia-smi` names its model, the most CPU and memory of its sandboxes, which Modal gives
/// each as both its request and its limit, and how long one takes to start, such as `{ gpu =
/// "H100!", gpu_model = "NVIDIA H100 80GB HBM3", cpu_millis = 4000, memory_bytes = 8589934592,
/// startup_seconds = 1800 }`; without `gpu` and `gpu_model`, it has none. With `usd_per_hour`,
/// such as `3.95`, it has the price that the operator says a sandbox costs.
// Without `deny_unknown_fields`, as `Settings`.
#[derive(Deserialize, Serialize)]
struct ClassTable {
    gpu: Option<Gpu>,
    gpu_model: Option<GpuModel>,
    cpu_millis: NonZeroU64,
    memory_bytes: NonZeroU64,
    startup_seconds: NonZeroU64,
    usd_per_hour: Option<UsdPerHour>,
}

/// A class of sandbox: what a run may rely on of it, and its GPU, if any. It reads and writes as
/// a table of the provider's settings' `classes`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "ClassTable", into = "ClassTable")]
pub struct SandboxClass {
    class: Class,
    gpu: Option<Gpu>,
}

/// A GPU as Modal's SDK takes it: its type, such as `H100`, `H100!` or `A100-80GB`, which Modal
/// refuses if it lacks it, then `:` and its count, for more than one, such as `A100-80GB:2`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
struct Gpu {
    written: String,
    count: NonZeroU32,
}

impl TryFrom<String> for Gpu {
    type Error = String;

    fn try_from(written: String) -> Result<Self, Self::Error> {
        let count = match written.split_once(':') {
            None => NonZeroU32::MIN,
            Some((_, count)) => count.parse().map_err(|_| {
                format!(
                    "GPU `{}` has the count `{}`, which is not a whole number of GPUs from 1 to \
                     {}: give one, as in `A100-80GB:2`",
                    written.escape_debug(),
                    count.escape_debug(),
                    u32::MAX
                )
            })?,
        };
        Ok(Self { written, count })
    }
}

impl From<Gpu> for String {
    fn from(gpu: Gpu) -> Self {
        gpu.written
    }
}

impl TryFrom<ClassTable> for SandboxClass {
    type Error = String;

    fn try_from(class: ClassTable) -> Result<Self, Self::Error> {
        let ClassTable {
            gpu,
            gpu_model,
            cpu_millis,
            memory_bytes,
            startup_seconds,
            usd_per_hour,
        } = class;
        let offered = match (&gpu, gpu_model) {
            (None, None) => None,
            (Some(gpu), Some(model)) => Some(ir::Gpu {
                count: gpu.count,
                model,
            }),
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "a class names one of `gpu` and `gpu_model`: name both, as `gpu = \"H100!\"` \
                     and `gpu_model = \"NVIDIA H100 80GB HBM3\"`, or neither"
                        .to_owned(),
                );
            }
        };
        let offers = Offers {
            cpu_millis,
            memory_bytes,
            gpu: offered,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: true,
            assets: true,
            trusted: false,
        };
        let class = Class {
            offers,
            startup_seconds,
            usd_per_hour,
        };
        Ok(Self { class, gpu })
    }
}

impl From<SandboxClass> for ClassTable {
    fn from(sandbox: SandboxClass) -> Self {
        let SandboxClass { class, gpu } = sandbox;
        let Class {
            offers,
            startup_seconds,
            usd_per_hour,
        } = class;
        // Its GPU's count is `gpu`'s, a class of the settings names no CPU's flags or model, and
        // every class holds companions and assets.
        let Offers {
            cpu_millis,
            memory_bytes,
            gpu: offered,
            cpu_features: _,
            cpu_model: _,
            companions: _,
            assets: _,
            trusted: _,
        } = offers;
        Self {
            gpu,
            gpu_model: offered.map(|offered| offered.model),
            cpu_millis,
            memory_bytes,
            startup_seconds,
            usd_per_hour,
        }
    }
}

#[derive(Debug)]
pub struct Commands {
    helper: Helper,
    dials_from: Ipv4Addr,
    classes: BTreeMap<Name, SandboxClass>,
}
