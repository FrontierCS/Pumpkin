//! The interface every provider implements.

use std::fmt;
use std::path::Path;

use schema::ir::{Asset, AssetFiles, AssetPath, Image, User};
use schema::sandbox::SocketDial;
pub use values::{
    AssetDigest, AssetRef, CompanionDial, CompanionImage, Connected, Console, Create, Created,
    Found, HeldAsset, ImageRef, Listed, ListenDials, Listened, Phase, PublishedAsset, Ready, Role,
    RunTag, SandboxId, SandboxdRef, UnixTime,
};

mod assets;
mod values;

pub use assets::lock_asset;
/// A publish returns [`PublishError::Interrupted`] when its caller asks to stop while it waits
/// for an engine slot or an asset lock.
pub use stdx::WaitError as PublishError;

/// Why a reap can't use a provider as a run recorded it.
#[derive(Clone, Debug)]
pub enum Unusable {
    /// The record, the configuration or the credentials name another provider than the run's,
    /// which the operator must restore.
    Refused(String),
    /// The provider can't be reached now, which a later reap may find otherwise.
    Unreached(String),
}

pub type Tell<'a> = dyn Fn(&SandboxId, &str) + Sync + 'a;

pub type Each<'a> = dyn FnMut(&SandboxId, Result<Found, String>) + 'a;

/// What a sweep of a run's sandboxes needs of a provider: to list and delete them.
///
/// An instance may implement it alone, reached for a sweep without being fit to run on; its
/// calls are bounded, and rest only on what the platform holds, as [`Provider`]'s are.
pub trait Sweep {
    /// One that is deleted has ended, and the platform no longer holds it. An id of no sandbox
    /// counts as deleted. One of another run's sandbox is refused, unless ids hold their run's
    /// ([`Connects::id`]).
    fn delete(&self, run: &RunTag, ids: &[SandboxId], tell: &Tell<'_>, each: &mut Each<'_>);

    /// It may leave out only a sandbox that has ended and been freed, and one whose id the run
    /// recorded before it existed ([`Connects::id`]).
    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String>;
}

/// A provider that a run has connected to, and the one way the run acts on it.
///
/// It publishes what sandboxes run, and creates, lists, reads and deletes sandboxes; a sandbox's
/// session doesn't pass through it. Each call returns within a bound: a [create](Creator::create)
/// by the deadline it is given, any other by one the provider's doc states. No call's outcome rests
/// on anything an earlier call left in the instance, only on what it is given and what the
/// platform holds: so another instance, connected to the same platform, may make any call in its
/// place, and a sandbox outlives the instance that created it.
pub trait Provider: Sweep + Send + Sync {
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

    /// The image holds `assets`, which are some only for a provider without
    /// [`assets`](Self::assets).
    fn publish_image(
        &self,
        image: &Image,
        user: User,
        sandboxd: &SandboxdRef,
        assets: &[Asset],
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError>;

    /// Publishes the static `sandboxd` binary at `path`, which a role's user can execute, so that
    /// this provider's sandboxes can run it.
    fn publish_sandboxd(
        &self,
        path: &Path,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError>;

    /// How its sandboxes meet the gateway, with the create that takes what each is given to.
    fn meeting(&self) -> Meeting<'_>;

    fn assets(&self) -> Option<&dyn Assets>;

    /// Reads what sandbox `id` of `run` has printed, its [`Console`]. Fails if `id` isn't one of
    /// `run`'s sandboxes, such as another run's.
    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String>;
}

/// How a provider's sandboxes meet the gateway, each way with the create of a sandbox that takes
/// what that way gives it ([`Provider::meeting`]).
pub enum Meeting<'p> {
    /// On the gateway's host, each dialing a socket of its own.
    Local(&'p dyn Creator<SocketDial>),
    /// Across the Internet, each container listening. The gateway dials `main` at an endpoint that
    /// its create gives, and each companion through the sandbox's relay.
    Listen(&'p dyn Listens),
    Connected(&'p dyn Connects),
}

pub trait Connects: Sync {
    /// It holds the run's id, and is known before the sandbox exists.
    fn id(&self, create: &Create) -> SandboxId;

    /// The time after which nothing more can come of `create`, even if the run's driver has died.
    fn settled(&self, create: &Create) -> UnixTime;

    fn said(&self, id: &SandboxId) -> String;

    /// Should the run's driver die, the sandbox ends by itself by
    /// [`create.hard_end`](Create::hard_end). If this fails, something of it may be left, for the
    /// caller to delete by its id.
    fn connect(
        &self,
        create: &Create,
        companions: &[CompanionImage],
        interrupted: &dyn Fn() -> bool,
        tell: &dyn Fn(&str),
    ) -> Result<Connected, String>;
}

/// A provider whose sandboxes listen ([`Meeting::Listen`]): their create, and what publishes the
/// images of the companions that they hold.
pub trait Listens: Creator<ListenDials, Listened> {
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
pub trait Assets: Sync {
    /// Fails if this provider's sandboxes can't hold an asset at `path`, saying why and where they
    /// could hold it. It reserves nothing.
    fn holds(&self, path: &AssetPath) -> Result<(), String>;

    /// Publishes `files`, whose digest is `digest`, so that this provider's sandboxes can hold
    /// them. It keeps them only if the bytes at each file's URL have the file's size and SHA-256.
    /// Otherwise it fails, naming the first file that didn't. It then keeps none of the files. A
    /// sandbox that it makes to fetch them carries `run`'s tag, so that `run`'s
    /// [`list`](Sweep::list) finds one left behind. While waiting for another run to publish,
    /// it returns [`PublishError::Interrupted`] if `interrupted` becomes true.
    fn publish_asset(
        &self,
        run: &RunTag,
        digest: &AssetDigest,
        files: &AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError>;
}

/// The create of a provider's sandboxes that are given `D` to meet the gateway by, which returns
/// `C`.
pub trait Creator<D, C = Created>: Sync {
    /// Creates the sandbox that `create` describes, given `dial`, once per [name](Create::name),
    /// and starts its `sandboxd`, by [`create.by`](Create::by). Should the run's driver die before
    /// deleting it, it ends by [`create.hard_end`](Create::hard_end), or with the driver if later:
    /// one on the driver's machine with its `sandboxd`, one elsewhere by itself.
    ///
    /// # Errors
    ///
    /// Fails if it can't be created or started by `create.by`, deleting what it made or saying
    /// what is left; [`list`](Sweep::list) finds what it can't name once the platform holds it.
    fn create(&self, create: &Create, dial: D) -> Result<C, String>;
}

/// What a provider holds for a run ([`Provider::reserve`]), until it is dropped.
pub struct Reservation(
    // Whatever the provider holds it by, such as a locked file.
    #[expect(
        dead_code,
        reason = "the reservation is held by owning it, and released by dropping it"
    )]
    Box<dyn Send + Sync>,
);

impl Reservation {
    /// A reservation that holds `held`, which releases what it holds when dropped.
    pub fn new(held: impl Send + Sync + 'static) -> Self {
        Self(Box::new(held))
    }
}

impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation").finish_non_exhaustive()
    }
}
