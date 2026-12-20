//! Standalone BuildKit daemon builder, OCI registry client, and local containerd image pruner.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use stdx::process::Failure;

mod build;
mod buildkit;
pub mod prune;
pub mod registry;

pub use build::{
    BuildContext, Building, Built, Hold, PreparedBuild, Recipe, Started, cancel_all, finish,
    mounted, sweep_dir, try_finish,
};
pub use buildkit::{
    BuildKit, BuildKitConfig, BuildKitHost, PendingBuild, RegistryTarget, RegistryTargets,
    TryStarted, local_image_name, sandboxd_tag,
};
pub use registry::{
    CredentialHelper, Login, ManifestRef, Registry, RegistryAddress, RegistryConfig,
    RepositoryName, Tag,
};

// Bound on short daemon queries such as `buildctl debug workers`.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_mins(2);

// Bound on a blocking image build and export (such as `publish_sandboxd`).
pub(crate) const PUSH_TIMEOUT: Duration = Duration::from_hours(2);

/// Accepted single-platform image manifest media types (OCI and Docker schema 2).
pub const MANIFEST_TYPES: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

/// A target image platform (`<os>/<architecture>`), such as `linux/amd64`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    os: String,
    architecture: String,
}

impl Platform {
    pub(crate) fn new(os: String, architecture: String) -> Self {
        Self { os, architecture }
    }

    /// Linux on x86-64 (`linux/amd64`), the only architecture static `sandboxd` is built for.
    pub fn sandboxd() -> Self {
        Self {
            os: "linux".to_owned(),
            architecture: "amd64".to_owned(),
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { os, architecture } = self;
        write!(f, "{os}/{architecture}")
    }
}

impl TryFrom<String> for Platform {
    type Error = String;

    fn try_from(platform: String) -> Result<Self, Self::Error> {
        let valid_part = |part: &str| {
            !part.is_empty()
                && part.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
        };
        let Some((os, architecture)) = platform.split_once('/') else {
            return Err(format!(
                "`{}` is not a platform: give `<os>/<architecture>`, such as `linux/amd64`",
                platform.escape_debug()
            ));
        };
        if !valid_part(os) || !valid_part(architecture) {
            return Err(format!(
                "`{}` is not a platform: give `<os>/<architecture>`, such as `linux/amd64`",
                platform.escape_debug()
            ));
        }
        Ok(Self {
            os: os.to_owned(),
            architecture: architecture.to_owned(),
        })
    }
}

impl Serialize for Platform {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Debug)]
pub(crate) enum Staging {
    InEngineDir,
    Separate(PathBuf),
}

/// Formats an unexpected subprocess failure with advice when killed by its timeout.
pub fn fix_reported(failure: &Failure) -> String {
    match failure {
        Failure::Unended { started: true, .. } => format!(
            "{}: check that the daemon runs and isn't overloaded",
            failure.unadvised()
        ),
        Failure::Unended { started: false, .. } => failure.unadvised(),
        Failure::Unstarted { .. } | Failure::Unwatched { .. } | Failure::Exited { .. } => {
            failure.to_string()
        }
    }
}
