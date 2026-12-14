//! Standalone BuildKit daemon builder, OCI registry client, and local containerd image pruner.

use std::path::PathBuf;
use std::time::Duration;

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

pub use oci::{MANIFEST_TYPES, Platform};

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
