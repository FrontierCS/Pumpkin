//! The rayrun provider: a sandbox for a role on rayrun.
//!
//! The provider reaches the rayrun API over the Internet. A sandbox's session runs
//! over a stream that the provider opens through rayrun's attach endpoint, which the gateway
//! speaks the session over ([`provider::Meeting::Attach`]).
//!
//! # Settings
//!
//! Only deserialization makes [`Settings`], from a table such as this, in TOML:
//!
//! ```toml
//! url = "https://api.rayrunos.com/v1"
//! token_file = "rayrun-token"
//! image_prefix = "pumpkin"
//! workspace_mb = 32768
//! attach_port = 7434
//! startup_seconds = 120
//!
//! classes.cpu2 = { cpu_cores = 2, memory_mb = 4096, usd_per_hour = 0.12 }
//! classes.cpu4 = { cpu_cores = 4, memory_mb = 8192, startup_seconds = 180 }
//! ```
//!
//! `token_file` and `ca_file`, if given, are relative to the configuration file's directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::num::{NonZeroU16, NonZeroU64};
use std::path::{Path, PathBuf};

use engine::Engine;
use provider::{
    Assets, AttachDial, Attached, Console, Create, Creator, ImageRef, Listed, Meeting, Provider,
    PublishError, Ready, Reservation, RunTag, SandboxId, SandboxdRef, Sweep, Undeleted,
};
use schema::ir::{Image, Name, Sha256Digest};
use schema::workflow::{Class, Offers, UsdPerHour};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use ureq::http::Uri;

mod assets;
mod attach;
mod client;
mod create;
mod images;

use assets::AssetCache;
use client::Client;

/// The label by which every sandbox of a run is found, and a delete knows one is the run's.
const RUN_LABEL: &str = "pumpkin.run";

/// The default workspace size of a sandbox, in MiB, as rayrun gives one.
const DEFAULT_WORKSPACE_MB: NonZeroU64 = NonZeroU64::new(32_768).unwrap();

/// The port at which a sandbox's `sandboxd` listens for the gateway's attach stream.
const DEFAULT_ATTACH_PORT: NonZeroU16 = NonZeroU16::new(7434).unwrap();

/// The default longest time a sandbox's start takes, in seconds.
const DEFAULT_STARTUP_SECONDS: NonZeroU64 = NonZeroU64::new(120).unwrap();

/// What a run may rely on when it places a role on rayrun: no class has a GPU, CPU features, or
/// a CPU model, and a sandbox holds no companions.
pub const POLICY: placement::Policy = placement::Policy {
    classes: placement::Classes::Configurable(|sandbox, companions| {
        sandbox.needs.gpu.is_none()
            && companions == 0
            && sandbox.needs.cpu_features.is_empty()
            && sandbox.needs.cpu_model.is_none()
    }),
    companions: None,
    asset_path: Some(assets::asset_held),
};

/// The provider's settings, in a table such as [the crate's](crate#settings).
// Without `deny_unknown_fields`, so that a reader of settings may ignore a key that a later
// version adds. A reader that refuses such a key finds it through `serde_ignored`.
#[derive(Clone, Debug, Deserialize)]
pub struct Settings {
    url: BaseUrl,
    token_file: PathBuf,
    ca_file: Option<PathBuf>,
    image_prefix: ImagePrefix,
    #[serde(default = "default_workspace_mb")]
    workspace_mb: NonZeroU64,
    #[serde(default = "default_attach_port")]
    attach_port: NonZeroU16,
    #[serde(default = "default_startup_seconds")]
    startup_seconds: NonZeroU64,
    classes: BTreeMap<Name, SandboxClass>,
}

impl Settings {
    /// The classes of sandbox that the settings state, by name, which [`Provider::ready`] gives.
    pub fn classes(&self) -> BTreeMap<Name, Class> {
        let classes = self.classes.iter();
        let startup = self.startup_seconds;
        classes
            .map(|(name, sandbox)| (name.clone(), sandbox.class(startup)))
            .collect()
    }

    /// Resolves `token_file` and `ca_file`, if relative, against `base`, the directory of the
    /// configuration file that named them.
    pub fn resolve(&mut self, base: &Path) {
        if self.token_file.is_relative() {
            self.token_file = base.join(&self.token_file);
        }
        if let Some(ca_file) = &mut self.ca_file
            && ca_file.is_relative()
        {
            *ca_file = base.join(&*ca_file);
        }
    }

    /// The rayrun token this provider's calls present, read from its file.
    fn token(&self) -> Result<String, String> {
        let path = &self.token_file;
        let token = fs::read_to_string(path).map_err(|error| {
            format!(
                "the rayrun token {} can't be read ({error}): write the token there, readable by \
                 this user alone",
                path.display()
            )
        })?;
        let token = token.trim();
        if token.is_empty() {
            return Err(format!(
                "the rayrun token {} is empty: write the account's API token there",
                path.display()
            ));
        }
        if token.split_whitespace().count() != 1 {
            return Err(format!(
                "the rayrun token {} holds whitespace: write the token alone, with no line breaks",
                path.display()
            ));
        }
        Ok(token.to_owned())
    }

    /// The DER certificate that this provider trusts as the API's CA, if the settings name one.
    fn ca(&self) -> Result<Option<Vec<u8>>, String> {
        let Some(path) = &self.ca_file else {
            return Ok(None);
        };
        let bytes = fs::read(path).map_err(|error| {
            format!(
                "the rayrun CA {} can't be read ({error}): write the DER certificate there",
                path.display()
            )
        })?;
        if bytes.is_empty() {
            return Err(format!(
                "the rayrun CA {} is empty: write the DER certificate there",
                path.display()
            ));
        }
        Ok(Some(bytes))
    }
}

fn default_workspace_mb() -> NonZeroU64 {
    DEFAULT_WORKSPACE_MB
}

fn default_attach_port() -> NonZeroU16 {
    DEFAULT_ATTACH_PORT
}

fn default_startup_seconds() -> NonZeroU64 {
    DEFAULT_STARTUP_SECONDS
}

/// The base URL of a rayrun API, such as `https://api.rayrunos.com/v1`, without a trailing `/`.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct BaseUrl(String);

impl BaseUrl {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for BaseUrl {
    type Error = String;

    fn try_from(url: String) -> Result<Self, Self::Error> {
        let url = url.trim_end_matches('/').to_owned();
        let refused = |what: &str| {
            format!(
                "`{}` is not a rayrun API's URL ({what}): give one such as \
                 `https://api.rayrunos.com/v1`",
                url.escape_debug()
            )
        };
        if url.contains('?') || url.contains('#') {
            return Err(refused("it names a query or a fragment"));
        }
        let uri =
            Uri::try_from(&url).map_err(|error| refused(&format!("it is not a URL ({error})")))?;
        let (secure, authority) = match (uri.scheme_str(), uri.authority()) {
            (Some("https"), Some(authority)) => (true, authority),
            (Some("http"), Some(authority)) => (false, authority),
            _ => return Err(refused("it is not an https or http URL")),
        };
        if authority.as_str().contains('@') {
            return Err(refused("it names a user"));
        }
        let host = authority.host();
        if host.is_empty() {
            return Err(refused("it names no host"));
        }
        if host.starts_with('[') {
            return Err(refused(
                "it names an IPv6 host, which this provider can't dial: name a DNS host or an \
                 IPv4 address",
            ));
        }
        if authority.as_str() != host && authority.port_u16().is_none() {
            return Err(refused("it names a port that is not a number up to 65535"));
        }
        if !secure
            && !host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        {
            return Err(refused("plain http reaches a host beyond the loopback"));
        }
        Ok(Self(url))
    }
}

/// The prefix of the names of the images this provider imports, such as `pumpkin`.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct ImagePrefix(String);

impl ImagePrefix {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ImagePrefix {
    type Error = String;

    fn try_from(prefix: String) -> Result<Self, Self::Error> {
        let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
        let valid = (1..=31).contains(&prefix.len())
            && prefix
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && prefix.chars().all(allowed);
        if !valid {
            return Err(format!(
                "`{}` is not an image name's prefix: use 1 to 31 characters from a-z, 0-9, `.`, \
                 `_` and `-`, starting with a letter or digit",
                prefix.escape_debug()
            ));
        }
        Ok(Self(prefix))
    }
}

/// A class of sandbox as its table holds it: the whole cores and MiB of memory that rayrun gives
/// each of its sandboxes, how long one takes to start, and the price that the operator says one
/// costs an hour.
// Without `deny_unknown_fields`, as `Settings`.
#[derive(Deserialize)]
struct ClassTable {
    cpu_cores: NonZeroU64,
    memory_mb: NonZeroU64,
    startup_seconds: Option<NonZeroU64>,
    usd_per_hour: Option<UsdPerHour>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ClassTable")]
struct SandboxClass {
    cpu_cores: NonZeroU64,
    memory_mb: NonZeroU64,
    startup_seconds: Option<NonZeroU64>,
    usd_per_hour: Option<UsdPerHour>,
}

impl TryFrom<ClassTable> for SandboxClass {
    type Error = String;

    fn try_from(table: ClassTable) -> Result<Self, Self::Error> {
        let ClassTable {
            cpu_cores,
            memory_mb,
            startup_seconds,
            usd_per_hour,
        } = table;
        if cpu_cores.get() > 32 {
            return Err(format!(
                "a rayrun class gives at most 32 vCPUs, and this one gives {}: give 1 to 32",
                cpu_cores.get()
            ));
        }
        if memory_mb.get() < 512 {
            return Err(format!(
                "a rayrun class gives at least 512 MiB of memory, and this one gives {}: give \
                 512 or more",
                memory_mb.get()
            ));
        }
        Ok(Self {
            cpu_cores,
            memory_mb,
            startup_seconds,
            usd_per_hour,
        })
    }
}

impl SandboxClass {
    /// What a run may rely on of a sandbox of this class, given the settings' default startup
    /// bound.
    fn class(&self, default_startup: NonZeroU64) -> Class {
        let offers = Offers {
            cpu_millis: NonZeroU64::new(self.cpu_cores.get().saturating_mul(1000))
                .unwrap_or(NonZeroU64::MIN),
            memory_bytes: NonZeroU64::new(self.memory_mb.get().saturating_mul(1 << 20))
                .unwrap_or(NonZeroU64::MIN),
            gpu: None,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: false,
            assets: true,
        };
        Class {
            offers,
            startup_seconds: self.startup_seconds.unwrap_or(default_startup),
            usd_per_hour: self.usd_per_hour,
        }
    }
}

/// The rayrun API, reached, with the engine that builds the images its sandboxes run.
///
/// Each call returns within a bound: a create's steps use its deadline, and the others a fixed
/// timeout.
pub struct Rayrun<'e> {
    settings: Settings,
    client: Client,
    assets: AssetCache,
    engine: &'e Engine,
    ready: Ready,
}

impl<'e> Rayrun<'e> {
    /// Reaches the rayrun API that `settings` name, with `engine`, which saves the images that
    /// rayrun imports. `assets` is the directory that caches the files of the roles' assets.
    /// Fails if the token can't be read.
    pub fn connect(settings: &Settings, engine: &'e Engine, assets: &Path) -> Result<Self, String> {
        let client = Client::new(settings.url.as_str(), settings.token()?, settings.ca()?);
        client.check()?;
        let assets = AssetCache::new(assets);
        let ready = Ready {
            report: json!({
                "url": settings.url.as_str(),
                "image_prefix": settings.image_prefix.as_str(),
                "workspace_mb": settings.workspace_mb.get(),
                "attach_port": settings.attach_port.get(),
            }),
            classes: settings.classes(),
        };
        Ok(Self {
            settings: settings.clone(),
            client,
            assets,
            engine,
            ready,
        })
    }

    /// Reaches the rayrun API that `settings` name, for a sweep of a run's sandboxes alone.
    pub fn reach(settings: &Settings) -> Result<Reached, String> {
        Ok(Reached {
            client: Client::new(settings.url.as_str(), settings.token()?, settings.ca()?),
        })
    }
}

/// A rayrun API reached for a sweep of a run's sandboxes alone.
pub struct Reached {
    client: Client,
}

impl Sweep for Reached {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        Sweep::delete(&self.client, run, ids)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        Sweep::list(&self.client, run)
    }
}

impl Provider for Rayrun<'_> {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    // rayrun admits each sandbox against its own host and quota, so a run holds nothing
    // beforehand.
    fn reserve(
        &self,
        _run: &RunTag,
        _phases: &[Vec<provider::Role>],
    ) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }

    // Each sandbox has a VM of its own, and its class states what it holds. rayrun refuses a
    // request that its host can't fit.
    fn fits(&self, _phases: &[Vec<provider::Role>]) -> Result<(), String> {
        Ok(())
    }

    // The engine must have the image, for `sandboxd`'s platform, before rayrun can import it.
    fn publish_image(
        &self,
        image: &Image,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        images::publish(self, image, interrupted)
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        sandboxd(path).map_err(PublishError::from)
    }

    // A sandbox's `sandboxd` listens, and the provider carries the gateway's session to it
    // through rayrun's attach endpoint.
    fn meeting(&self) -> Meeting<'_> {
        Meeting::Attach(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        Some(&self.assets)
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        self.client.console(run, id)
    }
}

impl Sweep for Rayrun<'_> {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        Sweep::delete(&self.client, run, ids)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        Sweep::list(&self.client, run)
    }
}

impl Creator<AttachDial, Attached> for Rayrun<'_> {
    fn create(&self, create: &Create, dial: AttachDial) -> Result<Attached, String> {
        create::create(self, create, dial)
    }
}

/// Publishes the static `sandboxd` at `path`, as [`Provider::publish_sandboxd`] asks: as its
/// path and its SHA-256, so that a create uploads only the file published.
fn sandboxd(path: &Path) -> Result<SandboxdRef, String> {
    let Some(shown) = path.to_str().filter(|_| path.is_absolute()) else {
        return Err(format!(
            "the sandboxd {} isn't at an absolute path of UTF-8: give one, as a rayrun sandbox \
             uploads a file by such a path",
            path.display()
        ));
    };
    let bytes = fs::read(path)
        .map_err(|error| format!("the sandboxd {shown} can't be read: {error}: give a file"))?;
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&bytes)));
    Ok(SandboxdRef::from(format!(
        "{shown}@{}",
        String::from(digest)
    )))
}
