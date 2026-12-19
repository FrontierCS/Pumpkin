use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::time::Duration;

use placement::CompanionLimit;
use provider::{
    CompanionDial, Create, Created, HeldAsset, ListenDials, Listened, Phase, RunTag, SandboxId,
    SandboxdRef, UnixTime,
};
use schema::ir::{AssetFile, AssetFiles, AssetPath, Gpu, User};
use schema::sandbox::{
    Endpoint, LISTEN_PORT, Listening, Relayed, SANDBOXCTL_PATH, SANDBOXD_GRANT, SANDBOXD_PATH,
    SANDBOXD_TLS_CERTIFICATE, SANDBOXD_TLS_KEY,
};
use schema::words::counted;
use schema::workflow::{MemoryBytes, Resources};
use serde::{Deserialize, Serialize};

use crate::images::{ImageId, asset_image, imported};

const RELAY_PORT: u16 = 7435;

// Modal documents the CPU-only range, and says the range with a GPU depends on its model:
// https://modal.com/docs/guide/resources
pub(super) fn resources(limits: Resources, gpu: Option<&Gpu>) -> Result<(), &'static str> {
    if gpu.is_none()
        && (!(125..=64_000).contains(&limits.cpu_millis.get())
            || !(128..=336 * 1024).contains(&limits.memory_bytes.mib()))
    {
        return Err("Modal CPU-only sandboxes require 0.125 to 64 CPUs and 128 MiB to 336 GiB");
    }
    Ok(())
}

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

const MODAL_FILES: &str = "/__modal";

pub(crate) fn asset_held(path: &AssetPath) -> Result<(), String> {
    let rest = path.as_str().strip_prefix(MODAL_FILES);
    if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
        return Err(format!("Modal keeps its own files in `{MODAL_FILES}`"));
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct Sandboxd<'a> {
    path: &'a str,
    at: Vec<&'static str>,
}

impl<'a> Sandboxd<'a> {
    pub(crate) fn published(sandboxd: &'a SandboxdRef, at: Vec<&'static str>) -> Self {
        Self {
            path: sandboxd.as_str(),
            at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Request<'a> {
    run: &'a str,
    role: &'a str,
    image: &'a str,
    sandboxd: Sandboxd<'a>,
    #[serde(flatten)]
    main: Start,
    ports: Vec<u16>,
    cpu_millis: u64,
    memory_mib: u64,
    gpu: Option<&'a str>,
    hard_end: u64,
    source: String,
    sidecars: Vec<Sidecar<'a>>,
    assets: Vec<Mount<'a>>,
}

#[derive(Serialize)]
struct Mount<'a> {
    path: &'a str,
    image: &'a str,
}

#[derive(Serialize)]
struct Start {
    args: Vec<String>,
    env: BTreeMap<&'static str, String>,
}

#[derive(Serialize)]
struct Sidecar<'a> {
    name: &'a str,
    image: &'a str,
    #[serde(flatten)]
    start: Start,
}

pub(crate) fn request<'a>(
    create: &'a Create,
    dials: &'a ListenDials,
    gpu: Option<&'a str>,
    source: Ipv4Addr,
) -> Result<Request<'a>, String> {
    let Create {
        run,
        name: _,
        role,
        instance: _,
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
            path: path.as_str(),
            image: asset_image(reference)?,
        })
    });
    let Resources {
        cpu_millis,
        memory_bytes,
    } = role.resources;
    Ok(Request {
        run: run.as_str(),
        role: role.name.as_str(),
        image: imported(image)?,
        sandboxd: Sandboxd::published(sandboxd, at),
        main: Start {
            args,
            env: BTreeMap::from([(SANDBOXD_GRANT, grant.digits())]),
        },
        ports,
        cpu_millis: cpu_millis.get(),
        memory_mib: memory_bytes.mib(),
        gpu,
        hard_end: hard_end.since_epoch().as_secs(),
        source: format!("{source}/32"),
        sidecars: sidecars.collect::<Result<_, _>>()?,
        assets: mounts.collect::<Result<_, String>>()?,
    })
}

fn sidecar(companion: &CompanionDial, by: UnixTime) -> Result<Sidecar<'_>, String> {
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
        name: name.as_str(),
        image: imported(image)?,
        start: Start { args, env },
    })
}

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

pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_hours(2);

// Each connect and each read of a fill's fetch may wait this long, the time that cargo lets a
// download stall:
// https://github.com/rust-lang/cargo/blob/ecb9851afd3095e988daaa35a48bc7f3cb748e04/src/cargo/util/network/http.rs#L202-L226
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// It turns a snapshot that hangs into a failure, and nothing else sizes it. A snapshot's time grows
// with its files, and the SDK's default of 55 s leaves large files little room:
// https://github.com/modal-labs/modal-client/blob/e2b9471f55b160328439a347c117f87a21ac7b69/py/modal/sandbox/_sandbox.py#L885-L892
pub(crate) const SNAPSHOT_TIMEOUT: Duration = Duration::from_mins(10);

const FILL_CPU_MILLIS: u64 = 4000;
const FILL_MEMORY_MIB: u64 = 4096;

const FILL_DIR: &str = "/fill";

const FILL_PYTHON: &str = "3.12";

/// The program of a fill's fetch, which `python3` runs with the directory, the fetch's bound and
/// each read's bound, in seconds. It takes the files as JSON on its standard input. It exits 0 once
/// each file is in the directory with its size and SHA-256, and all beneath it is read-only.
/// Otherwise it prints why the first file in the input's order failed, and exits 1.
// It follows at most 40 redirects, as Bazel's downloader does, and only those to `https`:
// https://github.com/bazelbuild/bazel/blob/06deebfb5b73f848de5a0ea0e00fcfaa26788d1f/src/main/java/com/google/devtools/build/lib/bazel/repository/downloader/HttpConnector.java#L56
const FETCH: &str = r#"
import hashlib, json, os, sys, time, urllib.error, urllib.request
from concurrent.futures import ThreadPoolExecutor

root, bound, stall = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
deadline = time.monotonic() + bound


class HttpsOnly(urllib.request.HTTPRedirectHandler):
    max_redirections = 40

    def redirect_request(self, request, fp, code, msg, headers, url):
        if not url.startswith("https://"):
            raise urllib.error.URLError(f"a redirect leads to {url}, which isn't `https`")
        return super().redirect_request(request, fp, code, msg, headers, url)


opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), HttpsOnly())


def fetch(file):
    path, url, size, sha256 = file["path"], file["url"], file["size"], file["sha256"]
    to = os.path.join(root, path)
    os.makedirs(os.path.dirname(to), exist_ok=True)
    digest, fetched, most = hashlib.sha256(), 0, size + 1
    try:
        with opener.open(url, timeout=stall) as response, open(to, "xb") as kept:
            while fetched < most:
                if time.monotonic() > deadline:
                    return f"fetching `{path}` from {url} failed: the fetch took over {bound} s"
                chunk = response.read1(min(1 << 20, most - fetched))
                if not chunk:
                    break
                digest.update(chunk)
                kept.write(chunk)
                fetched += len(chunk)
    except Exception as error:
        return f"fetching `{path}` from {url} failed: {type(error).__name__}: {error}"
    if fetched != size:
        held = f"ends after {fetched} of its {size} bytes"
        if fetched > size:
            held = f"holds more than its {size} bytes"
        return f"`{path}` from {url} {held}: give the size of the file that the URL serves"
    if digest.hexdigest() != sha256:
        return (
            f"`{path}` from {url} has the SHA-256 sha256:{digest.hexdigest()}, not the pinned "
            f"sha256:{sha256}: give the SHA-256 of the file that the URL serves"
        )
    os.chmod(to, 0o444)
    return None


files = json.load(sys.stdin)
with ThreadPoolExecutor(8) as pool:
    failed = [why for why in pool.map(fetch, files) if why is not None]
if failed:
    print(failed[0], file=sys.stderr)
    sys.exit(1)
dirs = set()
for file in files:
    parts = file["path"].split("/")[:-1]
    dirs.update(os.path.join(root, *parts[:count]) for count in range(1, len(parts) + 1))
for dir in sorted(dirs, key=len, reverse=True):
    os.chmod(dir, 0o555)
"#;

#[derive(Serialize)]
pub(crate) struct Fill<'a> {
    #[serde(flatten)]
    pub(crate) how: Filling,
    run: &'a str,
    files: Vec<Fetched<'a>>,
}

#[derive(Serialize)]
pub(crate) struct Filling {
    args: [&'static str; 2],
    python: &'static str,
    cpu_millis: u64,
    memory_mib: u64,
    timeout_seconds: u64,
    at: &'static str,
    fetch: Vec<String>,
    snapshot_seconds: u64,
    ttl_seconds: Option<u64>,
}

#[derive(Serialize)]
struct Fetched<'a> {
    path: &'a str,
    url: &'a str,
    size: u64,
    sha256: &'a str,
}

pub(crate) fn fill<'a>(run: &'a RunTag, files: &'a AssetFiles, timeout: Duration) -> Fill<'a> {
    let files = (files.as_slice().iter()).map(|file| {
        let AssetFile {
            path,
            url,
            size,
            sha256,
        } = file;
        Fetched {
            path: path.as_str(),
            url: url.as_str(),
            size: *size,
            sha256: sha256.hex(),
        }
    });
    let fetch = [
        "python3",
        "-I",
        "-c",
        FETCH,
        FILL_DIR,
        &FETCH_TIMEOUT.as_secs().to_string(),
        &STALL_TIMEOUT.as_secs().to_string(),
    ];
    let how = Filling {
        args: ["sleep", "infinity"],
        python: FILL_PYTHON,
        cpu_millis: FILL_CPU_MILLIS,
        memory_mib: FILL_MEMORY_MIB,
        timeout_seconds: timeout.as_secs(),
        at: FILL_DIR,
        fetch: fetch.map(str::to_owned).into(),
        snapshot_seconds: SNAPSHOT_TIMEOUT.as_secs(),
        ttl_seconds: None,
    };
    Fill {
        how,
        run: run.as_str(),
        files: files.collect(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filled {
    pub(crate) id: ImageId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Made {
    id: String,
    tunnels: Vec<Tunnel>,
    phases: Vec<Timed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tunnel {
    host: String,
    port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Timed {
    name: String,
    began_ns: u64,
    took_ns: u64,
}

impl Timed {
    fn phase(self, began: Duration) -> Phase {
        let Self {
            name,
            began_ns,
            took_ns,
        } = self;
        Phase {
            name,
            began: Duration::from_nanos(began_ns).saturating_sub(began),
            took: Duration::from_nanos(took_ns),
        }
    }
}

impl Made {
    pub(crate) fn listened(self, began: Duration, relayed: bool) -> Result<Listened, String> {
        let Self {
            id,
            tunnels,
            phases,
        } = self;
        let miscounted = |tunnels: Vec<Tunnel>| {
            format!(
                "the Modal helper's `create` gave sandbox {id}'s tunnels as a list of {}: \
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
        let phases = phases.into_iter().map(|timed| timed.phase(began));
        let created = Created {
            phases: phases.collect(),
            id: SandboxId::from(id),
        };
        Ok(Listened {
            created,
            main,
            relay,
        })
    }
}
