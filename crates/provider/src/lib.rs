//! The interface every provider implements.
//!
//! A provider is a crate `<name>` at `providers/<name>`.

use std::fmt;
use std::net::IpAddr;
use std::path::Path;

use schema::ir::{AssetFiles, AssetPath, Image, Name};
use schema::sandbox::{Attestation, PrivateDial};
pub use values::{
    AssetDigest, AssetRef, CompanionDial, Console, Create, Created, HeldAsset, ImageRef,
    ListenDials, Listened, Phase, PublishedAsset, Ready, Role, RunTag, SandboxId, SandboxdRef,
    Undeleted, UnixTime,
};

#[cfg(all(target_os = "linux", feature = "live"))]
mod assets;
#[cfg(all(target_os = "linux", feature = "live"))]
mod download;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use download::Download;
pub mod command;
pub mod operation;
pub mod simulation;
mod values;

#[cfg(all(target_os = "linux", feature = "live"))]
pub use assets::lock_asset;
/// A publisher returns [`PublishError::Interrupted`] when it stops at the caller's request.
pub use stdx::WaitError as PublishError;

/// The driver and every simulated provider must advance the same virtual clock.
pub trait Simulated {
    fn backend(&self) -> simulation::Backend<'_>;
    fn clock(&self) -> stdx::time::Virtual;

    /// Apply effects due through `now`, even after the issuing driver exits.
    /// Return the next strictly later wake on the installation clock.
    fn advance(&self, _now: std::time::Duration) -> Option<std::time::Duration> {
        None
    }

    fn assets(&self) -> Option<&dyn Assets> {
        None
    }

    fn reserve(&self, _run: &RunTag, _phases: &[Vec<Role>]) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }
}

/// What a sweep of a run's sandboxes needs of a provider: to list and delete them.
///
/// An instance may implement it alone, reached for a sweep without being fit to run on; its
/// calls are bounded, and rest only on what the platform holds, as [`Provider`]'s are.
pub trait Sweep {
    /// Resolve a launch recorded before dispatch. The driver may have died
    /// before sending it or before receiving the reply. An empty listing
    /// cannot rule out a sandbox that has yet to become visible.
    fn locate(&self, _run: &RunTag, _name: &schema::ir::Name) -> Result<SandboxId, String> {
        Err("this provider cannot locate a launch by name".into())
    }

    /// Establish whether the operation recorded before dispatch took effect.
    /// A negative lookup cannot release a request that might still complete.
    fn confirm(
        &self,
        _run: &RunTag,
        _id: &SandboxId,
        _operation: &serde_json::Value,
    ) -> Result<(), String> {
        Err("this provider cannot resolve the pending create".into())
    }

    /// Deletes the sandboxes of `run` that `ids` name, running or not, and returns once each has
    /// ended and been freed: nothing runs in it, and the platform no longer holds it. Absence only
    /// counts if the provider can rule out a late or temporarily hidden sandbox.
    ///
    /// An id of another run's sandbox, or of one whose run the provider can't tell, is refused and
    /// left untouched; a sandbox whose delete fails may still run. Each id is tried on its own:
    /// [`Undeleted`] holds each of `ids` that failed, with why, and no other id; every other is
    /// deleted all the same.
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted>;

    /// List every sandbox tagged with `run` until it is stopped and freed,
    /// including those that appear after a create times out. A listing can lag
    /// a launch, so an omission cannot prove release. Cleanup also submits
    /// recorded IDs to [`Self::delete`].
    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String>;
}

/// A connected provider supplies sandbox operations through [`Self::meeting`].
///
/// Sandboxes can outlive this connection, so a fresh connection must be
/// able to sweep the run.
pub trait Provider {
    /// What the provider declared when the run connected to it.
    fn ready(&self) -> &Ready;

    /// Holds for `run` what its roles on this provider need, beside what other runs hold, until the
    /// [`Reservation`] is dropped or its process ends: `phases` are the run's roles, those of a
    /// phase running at once, [`instances`](Role::instances) of each. A shared host gives each
    /// create its [instance](Create::instance)'s share; a host of its own holds nothing. Fails,
    /// holding nothing, if the run's needs don't fit beside other runs', saying what does.
    ///
    /// # Panics
    ///
    /// If a role is in more than one phase.
    fn reserve(&self, run: &RunTag, phases: &[Vec<Role>]) -> Result<Reservation, String>;

    /// Fails, saying why, if `phases`, as [`reserve`](Self::reserve) takes them, need more than
    /// this provider ever holds for one run, whatever other runs hold. Holds nothing. By default,
    /// as of a provider that gives each sandbox a host of its own, it fails none.
    fn fits(&self, _phases: &[Vec<Role>]) -> Result<(), String> {
        Ok(())
    }

    /// Publishes `image`, a role's, so that this provider's sandboxes can run it.
    fn publish_image(
        &self,
        image: &Image,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError>;

    /// Publishes the static `sandboxd` binary at `path`, which a role's user can execute, so that
    /// this provider's sandboxes can run it.
    fn publish_sandboxd(
        &self,
        path: &Path,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError>;

    fn meeting(&self) -> Meeting<'_>;

    /// What publishes the assets that its sandboxes hold, if they hold any.
    fn assets(&self) -> Option<&dyn Assets> {
        None
    }
}

/// The sandbox operations and credentials for each way of reaching the gateway.
/// Each launch has one [startup deadline](Create::by). The provider uses
/// the [hard end](Create::hard_end) to set any shutdown timers it supports.
#[derive(Clone, Copy)]
pub enum Meeting<'p> {
    /// On the gateway's host, each dialing a socket of its own.
    Local(&'p dyn operation::Prepare),
    /// On a private network that the gateway's host is on, each dialing a TCP address the host
    /// has there, and presenting an attestation that the check its create gives admits.
    Private(&'p dyn command::Service<PrivateDial, (Created, Admits)>),
    /// Across the Internet, each container listening. The gateway dials `main` at an endpoint that
    /// its create gives, and each companion through the sandbox's relay.
    Listen {
        service: &'p dyn command::Service<ListenDials, Listened>,
        /// Only providers that offer multi-container runners need a publisher.
        companions: Option<&'p dyn CompanionImages>,
    },
}

pub trait CompanionImages {
    /// Publishes `images`, each a companion's, so that this provider's sandboxes can run each
    /// beside `main`, under `sandboxd` as it published it. Returns one reference for each image,
    /// in the order of `images`, for a create to name ([`CompanionDial::image`]).
    fn publish_companion_images(
        &self,
        images: &[Image],
        sandboxd: &SandboxdRef,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Vec<ImageRef>, PublishError>;
}

/// What a provider whose sandboxes hold assets ([`Create::assets`]) gives from
/// [`Provider::assets`].
pub trait Assets {
    /// Fails if this provider's sandboxes can't hold an asset at `path`, saying why and where they
    /// could hold it. It reserves nothing.
    fn holds(&self, path: &AssetPath) -> Result<(), String>;

    /// Verify each file's size and SHA-256 before publishing it. On failure
    /// keep none and name the first file that failed. Return [`PublishError::Interrupted`]
    /// if asked to stop while waiting for another publisher. Return
    /// [`Publication::Fill`] if fetching the files needs a sandbox.
    fn publish_asset<'a>(
        &'a self,
        digest: &AssetDigest,
        files: &'a AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Publication<'a>, PublishError>;
}

pub enum Publication<'a> {
    Ready(PublishedAsset),
    Fill(Box<dyn Fill + 'a>),
}

/// A temporary sandbox for an asset cache miss. Follow the same launch
/// protocol as [`command::Service::start`], fetching only in [`command::Step::Setup`].
pub trait Fill {
    fn operations(&self) -> &dyn command::Operations;
    fn start(
        &self,
        run: &RunTag,
        name: &Name,
        began: std::time::Duration,
    ) -> command::Pending<'_, Result<AssetRef, String>>;
    /// Called only after the driver has confirmed and recorded the sandbox's release.
    fn cache(self: Box<Self>, reference: &AssetRef) -> Result<(), String>;
}

/// Checks whether an attestation from a peer IP belongs to the created sandbox.
///
/// Must be fast and deterministic. Refusal messages are sent to the peer, so omit secrets and
/// details not already in the attestation.
pub type Admits = Box<dyn Fn(&Attestation, IpAddr) -> Result<(), String>>;

/// The last resource a create may have allocated. Withdraw the checkpoint
/// only when no operation could have reached the provider.
pub enum Checkpoint<'a> {
    Pending(&'a SandboxId, serde_json::Value),
    Withdrawn,
    /// An ID assigned after dispatch must survive even a failed record write.
    Allocated(SandboxId),
}

/// What a provider holds for a run ([`Provider::reserve`]), until it is dropped.
pub struct Reservation {
    _held: Box<dyn std::any::Any>,
}

impl Reservation {
    pub fn new(held: impl std::any::Any) -> Self {
        Self {
            _held: Box::new(held),
        }
    }
}

impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation").finish_non_exhaustive()
    }
}
