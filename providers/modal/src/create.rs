//! Sandbox creation requests and replies.
//!
//! The request states what each container of the sandbox starts with. That is `sandboxd`'s
//! argument vector, and the environment that holds what `sandboxd` alone is given. For `main`, it
//! is also the ports that get a tunnel.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::time::Duration;

use placement::CompanionLimit;
use provider::{
    AssetRef, CompanionDial, Create, Created, HeldAsset, ImageRef, ListenDials, Listened, Phase,
    SandboxdRef, UnixTime,
};
use schema::ir::{AssetPath, Gpu, User};
use schema::sandbox::{
    Endpoint, LISTEN_PORT, Listening, Relayed, SANDBOXCTL_PATH, SANDBOXD_GRANT, SANDBOXD_PATH,
    SANDBOXD_TLS_CERTIFICATE, SANDBOXD_TLS_KEY,
};
use schema::words::counted;
use schema::workflow::{MemoryBytes, Resources};
use serde::{Deserialize, Serialize};

/// The port at which `main`'s `sandboxd` relays to the sandbox's companions, behind a tunnel of
/// its own.
// The port after `LISTEN_PORT`, which IANA's registry leaves unassigned too.
const RELAY_PORT: u16 = 7435;

/// What a published `sandboxd`'s reference holds between its path and its digest.
const DIGEST: &str = "@sha256:";

// GPU limits depend on the model. Only the CPU-only range is published.
pub(super) fn resources(limits: Resources, gpu: Option<&Gpu>) -> Result<(), &'static str> {
    if gpu.is_none()
        && (!(125..=64_000).contains(&limits.cpu_millis.get())
            || !(128..=336 * 1024).contains(&limits.memory_bytes.mib()))
    {
        return Err("Modal CPU-only sandboxes require 0.125 to 64 CPUs and 128 MiB to 336 GiB");
    }
    Ok(())
}

// The CPU and memory thresholds come from testing which reservations Modal accepts.
const CPU_MILLIS_PER_COMPANION: u64 = 32;
const MEMORY_BYTES_PER_COMPANION: u64 = 32 * MemoryBytes::PER_MIB;
// Modal documents the overall sidecar cap at https://modal.com/docs/guide/sandbox-sidecars
const MAX_COMPANIONS: usize = 250;

fn companions_held(resources: Resources) -> usize {
    let Resources {
        cpu_millis,
        memory_bytes,
    } = resources;
    let count = |amount: u64, each: u64| usize::try_from(amount / each).unwrap_or(usize::MAX);
    let by_cpu = count(cpu_millis.get(), CPU_MILLIS_PER_COMPANION);
    let by_memory = count(memory_bytes.get(), MEMORY_BYTES_PER_COMPANION);
    MAX_COMPANIONS.min(by_cpu).min(by_memory)
}

fn companion_reason(resources: Resources, held: usize) -> String {
    if held == MAX_COMPANIONS {
        return format!("a Modal sandbox holds at most {MAX_COMPANIONS} companions");
    }
    let Resources {
        cpu_millis,
        memory_bytes,
    } = resources;
    format!(
        "a Modal sandbox holds {} for needs of {cpu_millis} thousandths of a CPU and {}",
        counted(held, "companion"),
        binary(memory_bytes.get())
    )
}

pub(crate) const COMPANIONS: CompanionLimit = CompanionLimit {
    capacity: companions_held,
    explain: companion_reason,
};

/// `bytes` exactly, in the largest binary unit that divides it, as "3 GiB" or "1536 MiB".
fn binary(bytes: impl Into<u128>) -> String {
    let bytes = bytes.into();
    let units = [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")];
    match units
        .into_iter()
        .find(|(unit, _)| bytes.is_multiple_of(*unit))
    {
        Some((unit, name)) => format!("{} {name}", bytes / unit),
        None => format!("{bytes} bytes"),
    }
}

// Modal keeps its own files here in each container. An image mounted here hides them from Modal,
// which then refuses each later mount in the sandbox as "not a directory".
const MODAL_FILES: &str = "/__modal";

pub(crate) fn asset_held(path: &AssetPath) -> Result<(), String> {
    let rest = path.as_str().strip_prefix(MODAL_FILES);
    if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
        return Err(format!("Modal keeps its own files in `{MODAL_FILES}`"));
    }
    Ok(())
}

const ID_PREFIX: &str = "im-";

/// The id of an image of Modal's: `im-`, then letters and digits.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct ImageId(String);

#[cfg(all(target_os = "linux", feature = "live"))]
impl ImageId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ImageId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        let rest = id.strip_prefix(ID_PREFIX).unwrap_or_default();
        if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(format!(
                "`{}` is no id of an image of Modal's: expected `{ID_PREFIX}`, then letters and \
                 digits",
                id.escape_debug()
            ));
        }
        Ok(Self(id))
    }
}

#[cfg(all(target_os = "linux", feature = "live"))]
impl From<ImageId> for AssetRef {
    fn from(id: ImageId) -> Self {
        Self::from(id.0)
    }
}

fn asset_image(asset: &AssetRef) -> Result<&str, String> {
    match ImageId::try_from(asset.as_str().to_owned()) {
        Ok(_) => Ok(asset.as_str()),
        Err(_) => Err(format!(
            "`{}` is no asset this provider published: publish one first",
            asset.as_str()
        )),
    }
}

/// The id in Modal of `image`, as its reference holds it.
fn imported(image: &ImageRef) -> Result<&str, String> {
    match image.as_str().split_once('@') {
        Some((imported, _)) => Ok(imported),
        None => Err(format!(
            "`{}` is no image this provider published: publish one first",
            image.as_str()
        )),
    }
}

/// The published `sandboxd`, for the helper to put into an image. It is the file at `path` on
/// this machine, and goes at each path of `at` in the image. The helper first checks that the
/// file's SHA-256 is still `sha256`.
#[derive(Serialize)]
pub(crate) struct Sandboxd<'a> {
    path: &'a str,
    sha256: &'a str,
    at: Vec<&'static str>,
}

impl<'a> Sandboxd<'a> {
    /// `sandboxd` as this provider published it, for an image that is to have it at each of `at`.
    pub(crate) fn published(
        sandboxd: &'a SandboxdRef,
        at: Vec<&'static str>,
    ) -> Result<Self, String> {
        let Some((path, sha256)) = sandboxd.as_str().rsplit_once(DIGEST) else {
            return Err(format!(
                "`{}` is no sandboxd this provider published: publish one first",
                sandboxd.as_str()
            ));
        };
        Ok(Self { path, sha256, at })
    }
}

pub(super) struct Requests<'a> {
    pub create: Request<'a>,
    pub setup: Setup,
}

/// What the helper's `create` is asked: a sandbox of `run`, for `role`. Its `main` runs `image`,
/// by its id in Modal, with `sandboxd` attached, and starts as `main` says.
#[derive(Serialize)]
pub(crate) struct Request<'a> {
    run: &'a str,
    name: &'a str,
    role: &'a str,
    image: &'a str,
    sandboxd: Sandboxd<'a>,
    #[serde(flatten)]
    main: Start,
    /// Setup returns the tunnels in this order.
    ports: Vec<u16>,
    cpu_millis: u64,
    memory_mib: u64,
    gpu: Option<&'a str>,
    hard_end_ns: u128,
    /// The only source, a CIDR, that the sandbox's tunnels take connections from.
    source: String,
}

#[derive(Serialize)]
pub(super) struct Setup {
    run: String,
    name: String,
    ports: Vec<u16>,
    /// The sandbox's companions, in their declared order.
    sidecars: Vec<Sidecar>,
    /// The images that `main` mounts, in their role's order.
    assets: Vec<Mount>,
}

/// An image that `main` mounts at `path`. Its `image` is a bare id in Modal, `im-…`, with no
/// `@sha256:` digest.
#[derive(Serialize)]
struct Mount {
    path: String,
    image: String,
}

/// What a container starts with: its command, which is `sandboxd`'s, and the variables of its
/// environment, which hold what `sandboxd` alone is given.
#[derive(Serialize)]
struct Start {
    args: Vec<String>,
    env: BTreeMap<&'static str, String>,
}

/// A companion, as the sidecar that the helper makes for it. It has its name in the sandbox, and
/// what it starts with. Its `image`, by its id in Modal, holds `sandboxd`.
#[derive(Serialize)]
struct Sidecar {
    name: String,
    image: String,
    #[serde(flatten)]
    start: Start,
}

/// The helper's request for the sandbox that `create` describes, whose containers are given
/// `dials`. Its class has `gpu`, as Modal names one, and its tunnels take connections from
/// `source` alone. Fails if Modal can't make that sandbox, or the provider published none of what
/// it names.
pub(crate) fn request<'a>(
    create: &'a Create,
    dials: &ListenDials,
    gpu: Option<&'a str>,
    source: Ipv4Addr,
) -> Result<Requests<'a>, String> {
    let Create {
        run,
        name,
        role,
        // Each sandbox has resources of its own, whichever instance of its role it is.
        instance: _,
        // Taken as the parameter `gpu`.
        class: _,
        image,
        assets,
        sandboxd,
        ops,
        model,
        hard_end,
        by,
    } = create;
    let ListenDials { main, companions } = dials;
    let Listening { grant } = main;
    let mut at = vec![SANDBOXD_PATH];
    let mut args = listening(*by, role.user);
    if *ops {
        at.push(SANDBOXCTL_PATH);
        args.push("--ops".to_owned());
    }
    if *model {
        args.push("--model".to_owned());
    }
    let mut ports = vec![LISTEN_PORT];
    // `sandboxd` refuses a relay that carries to no companion, so a sandbox without any has none.
    if !companions.is_empty() {
        args.extend(["--relay".to_owned(), format!("0.0.0.0:{RELAY_PORT}")]);
        for companion in companions {
            args.extend(["--relayed".to_owned(), companion.name.to_string()]);
        }
        ports.push(RELAY_PORT);
    }
    let sidecars = companions.iter().map(|companion| sidecar(companion, *by));
    let mounts = (assets.iter()).map(|HeldAsset { path, reference }| {
        Ok(Mount {
            path: path.as_str().to_owned(),
            image: asset_image(reference)?.to_owned(),
        })
    });
    let Resources {
        cpu_millis,
        memory_bytes,
    } = role.resources;
    let create = Request {
        run: run.as_str(),
        name: name.as_str(),
        role: role.name.as_str(),
        image: imported(image)?,
        sandboxd: Sandboxd::published(sandboxd, at)?,
        main: Start {
            args,
            env: BTreeMap::from([(SANDBOXD_GRANT, grant.digits())]),
        },
        ports: ports.clone(),
        cpu_millis: cpu_millis.get(),
        memory_mib: memory_bytes.mib(),
        gpu,
        hard_end_ns: hard_end.since_epoch().as_nanos(),
        source: format!("{source}/32"),
    };
    let setup = Setup {
        run: run.as_str().to_owned(),
        name: name.to_string(),
        ports,
        sidecars: sidecars.collect::<Result<_, _>>()?,
        assets: mounts.collect::<Result<_, String>>()?,
    };
    Ok(Requests { create, setup })
}

/// The sidecar of the companion that `companion` describes, in a sandbox whose start is due by
/// `by`.
fn sidecar(companion: &CompanionDial, by: UnixTime) -> Result<Sidecar, String> {
    let CompanionDial {
        name,
        image,
        user,
        relayed: Relayed { grant, identity },
    } = companion;
    let mut args = listening(by, *user);
    args.push("--tls".to_owned());
    let env = BTreeMap::from([
        (SANDBOXD_GRANT, grant.digits()),
        (SANDBOXD_TLS_CERTIFICATE, identity.certificate_digits()),
        (SANDBOXD_TLS_KEY, identity.key_digits()),
    ]);
    Ok(Sidecar {
        name: name.to_string(),
        image: imported(image)?.to_owned(),
        start: Start { args, env },
    })
}

/// The command of a `sandboxd` that becomes `user` as it starts. It listens at `LISTEN_PORT`, at
/// every address of its container, until `by`.
// Modal starts it as root, behind its own first process, `dumb-init`.
fn listening(by: UnixTime, user: User) -> Vec<String> {
    let User { uid, gid } = user;
    let by = by.since_epoch().as_secs();
    let args = [
        SANDBOXD_PATH.to_owned(),
        format!("0.0.0.0:{LISTEN_PORT}"),
        "--listen".to_owned(),
        "--by".to_owned(),
        by.to_string(),
        "--user".to_owned(),
        format!("{uid}:{gid}"),
    ];
    args.into()
}

#[derive(Deserialize)]
pub(super) struct Made {
    pub id: crate::helper::Id,
    #[serde(flatten)]
    timings: Timings,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Timings {
    Measured { phases: Vec<Timed> },
    // A bad measurement must not hide a sandbox ID from cleanup.
    Invalid(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ready {
    tunnels: Vec<Tunnel>,
    phases: Vec<Timed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tunnel {
    host: String,
    port: u16,
}

/// A step of the helper's `create`, with when it began and how long it took, in nanoseconds. It
/// began by the machine's monotonic clock, which `stdx::time::Machine` reads too.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Timed {
    name: String,
    began_ns: u64,
    took_ns: u64,
}

impl Timed {
    /// The step as a phase of a create that began at `began`, by the machine's monotonic clock.
    fn phase(self, began: Duration) -> Phase {
        let Self {
            name,
            began_ns,
            took_ns,
        } = self;
        Phase {
            name,
            // The helper reads the clock after `began`, so only its bug makes a step begin before.
            // Such a step shows at the create's start, rather than fail the create.
            began: Duration::from_nanos(began_ns).saturating_sub(began),
            took: Duration::from_nanos(took_ns),
        }
    }
}

impl Made {
    pub(super) fn created(self, began: Duration) -> Result<Created, String> {
        let id = self.id.0;
        let Timings::Measured { phases } = self.timings else {
            return Err(format!("invalid timings for Modal sandbox {}", id.as_str()));
        };
        Ok(Created {
            id,
            phases: phases.into_iter().map(|timed| timed.phase(began)).collect(),
        })
    }
}

impl Ready {
    pub(super) fn listened(
        self,
        mut created: Created,
        began: Duration,
        relayed: bool,
    ) -> Result<Listened, String> {
        let Self { tunnels, phases } = self;
        let id = created.id.as_str();
        let miscounted = |tunnels: Vec<Tunnel>| {
            format!(
                "the Modal helper's `setup` gave sandbox {id}'s tunnels as a list of {}: \
                 expected one for each port that it was asked for",
                tunnels.len()
            )
        };
        let endpoint = |what: &str, tunnel: Tunnel| {
            Endpoint::new(tunnel.host, tunnel.port).map_err(|error| {
                format!("Modal's tunnel to sandbox {id}'s {what} isn't an endpoint: {error}")
            })
        };
        let (main, relay) = if relayed {
            let [main, relay] = <[Tunnel; 2]>::try_from(tunnels).map_err(miscounted)?;
            (main, Some(endpoint("relay", relay)?))
        } else {
            let [main] = <[Tunnel; 1]>::try_from(tunnels).map_err(miscounted)?;
            (main, None)
        };
        let main = endpoint("`main`", main)?;
        created
            .phases
            .extend(phases.into_iter().map(|timed| timed.phase(began)));
        Ok(Listened {
            created,
            main,
            relay,
        })
    }
}
