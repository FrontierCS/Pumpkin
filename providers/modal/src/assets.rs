//! The assets that the provider's sandboxes hold. Each is an image of Modal's that a fill made. A
//! fill's sandbox fetches an asset's files, checks each one's size and SHA-256, and snapshots them.
//!
//! Each machine fills its own images, rather than sharing one by a name on Modal. Anyone with the
//! workspace's token could point such a name at an image of other files, and no create checks the
//! files it mounts. The machine records each image's id ([`Fills`]), and reuses it while Modal
//! holds the image. It fills a digest once, however many runs publish it at once.

use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use provider::{AssetDigest, AssetRef, Assets, PublishError, PublishedAsset, RunTag};
use schema::ir::{AssetFile, AssetFiles, AssetPath, Sha256Digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stdx::{Context as _, Deadline};

use crate::Modal;
use crate::create::{self, ImageId};
use crate::helper::{ASK_TIMEOUT, EXPECTED, Request};

/// How long Modal lets a fill's sandbox run. One `ASK_TIMEOUT` covers its steps besides the fetch
/// and the snapshot.
const FILL_TIMEOUT: Duration = FETCH_TIMEOUT
    .saturating_add(SNAPSHOT_TIMEOUT)
    .saturating_add(ASK_TIMEOUT);

/// How long the helper's `fill` may run before it is killed. One `ASK_TIMEOUT` covers its steps
/// outside the sandbox's run.
const CALL_TIMEOUT: Duration = FILL_TIMEOUT.saturating_add(ASK_TIMEOUT);

/// The ids of the images that this machine's fills made. Only the machine's user reaches them.
#[derive(Debug)]
pub(crate) struct Fills {
    dir: PathBuf,
}

impl Fills {
    pub(crate) fn in_dir(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
        }
    }

    /// The record of the fill of `digest` that `how` makes, once no other publish on the machine
    /// holds it.
    // The record's name holds `how` too, so a publish fills again once `how` changes. Bazel
    // likewise counts a fetched repository out of date once its rule's fingerprint differs from the
    // one in its marker file:
    // https://github.com/bazelbuild/bazel/blob/06deebfb5b73f848de5a0ea0e00fcfaa26788d1f/src/main/java/com/google/devtools/build/lib/rules/repository/RepositoryDelegatorFunction.java#L563-L588
    // https://github.com/bazelbuild/bazel/blob/06deebfb5b73f848de5a0ea0e00fcfaa26788d1f/src/main/java/com/google/devtools/build/lib/rules/repository/RepositoryDelegatorFunction.java#L622-L627
    fn lock(
        &self,
        digest: &AssetDigest,
        how: &Filling,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Record<'_>, PublishError> {
        let how = serde_json::to_vec(how)
            .map_err(|error| format!("writing a fill's request as JSON failed: {error}"))?;
        let how = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&how)));
        let name = format!("{}-{}", digest.hex(), how.hex());
        let made = DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&self.dir);
        made.context(self.dir.display())?;
        let lock = self.dir.join(format!(".{name}.lock"));
        let lock = provider::lock_asset(&lock, interrupted)?;
        Ok(Record {
            dir: &self.dir,
            name,
            _lock: lock,
        })
    }
}

/// The record of a fill, which its holder alone reads and writes until it drops.
struct Record<'f> {
    dir: &'f Path,
    name: String,
    _lock: File,
}

impl Record<'_> {
    /// The id that the fill recorded, if any. A record whose text is no image id counts as none.
    fn image(&self) -> Result<Option<ImageId>, String> {
        let path = self.dir.join(&self.name);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(ImageId::try_from(text).ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("reading {} failed: {error}", path.display())),
        }
    }

    // If the process dies, the rename leaves the earlier id or this one whole. Nothing syncs the
    // record, so a machine's crash can leave it empty or missing, which `image` counts as none.
    fn record(&self, image: &ImageId) -> Result<(), String> {
        let part = self.dir.join(format!(".{}.part", self.name));
        fs::write(&part, image.as_str()).context(part.display())?;
        let path = self.dir.join(&self.name);
        fs::rename(&part, &path).context(format_args!("recording {}", path.display()))
    }
}

impl Assets for Modal {
    // A path where the role's image has a file passes, as this isn't given the image. The create's
    // mount refuses it.
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        create::asset_held(path).map_err(|reason| format!("{reason}: hold the asset outside it"))
    }

    /// Publishes `files` as [`Assets::publish_asset`] asks, once any other publish of `digest` on
    /// the machine has ended. A fill that fails keeps nothing.
    fn publish_asset(
        &self,
        run: &RunTag,
        digest: &AssetDigest,
        files: &AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError> {
        let helper = &self.commands.helper;
        let fill = fill(run, files);
        let record = self.fills.lock(digest, &fill.how, interrupted)?;
        if let Some(image) = record.image()? {
            let request = Request::Held {
                image: image.as_str(),
            };
            if helper.call::<bool>(&request, Deadline::after(ASK_TIMEOUT), EXPECTED)? {
                return Ok(PublishedAsset {
                    reference: AssetRef::from(image),
                    fetched: false,
                });
            }
        }
        let expected = format!(
            "expected the fill to end within {} s: a server that serves slowly can't finish its \
             fetch within {} s, so run it again later",
            CALL_TIMEOUT.as_secs(),
            FETCH_TIMEOUT.as_secs()
        );
        let request = Request::Fill(&fill);
        let filled = helper.call(&request, Deadline::after(CALL_TIMEOUT), &expected);
        let Filled { id } = filled.map_err(|error| {
            format!("{error}; a fill that fails keeps nothing, so a run again fills it anew")
        })?;
        record.record(&id)?;
        Ok(PublishedAsset {
            reference: AssetRef::from(id),
            fetched: true,
        })
    }
}

// It bounds a fill's fetch of all of an asset's files. It is sized only to end the fetch of a
// server that trickles, as the engine's `PUSH_TIMEOUT` ends a push that hangs. At 10 MiB a
// second, it admits 70 GiB.
const FETCH_TIMEOUT: Duration = Duration::from_hours(2);

// Each connect and each read of a fill's fetch may wait this long, the time that cargo lets a
// download stall:
// https://github.com/rust-lang/cargo/blob/ecb9851afd3095e988daaa35a48bc7f3cb748e04/src/cargo/util/network/http.rs#L202-L226
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// It turns a snapshot that hangs into a failure, and nothing else sizes it. A snapshot's time grows
// with its files, and the SDK's default of 55 s leaves large files little room:
// https://github.com/modal-labs/modal-client/blob/e8a24c8e304766d1b3b6905f297e3f43d08e1d93/py/modal/sandbox/_sandbox.py#L863-L870
const SNAPSHOT_TIMEOUT: Duration = Duration::from_mins(10);

/// The CPU and memory of a fill's sandbox, with room for the fetches that `FETCH` runs at once,
/// and their hashes. Its files go to the mounted image, so memory doesn't cap an asset's size.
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

/// What the helper's `fill` is asked: an image of an asset's `files`, made as `how` says, by a
/// sandbox that carries the tag of `run`.
#[derive(Serialize)]
pub(crate) struct Fill<'a> {
    #[serde(flatten)]
    how: Filling,
    run: &'a str,
    files: Vec<Fetched<'a>>,
}

/// How a fill makes an image, whatever its files. Its sandbox runs `args`, on Modal's
/// `debian_slim` with `python`, and has Internet access, `cpu_millis` and `memory_mib`. Modal ends
/// it after `timeout_seconds`. It mounts an empty image at `at`, then runs `fetch` with the files
/// as JSON on its standard input. Once that exits 0, the helper snapshots `at` within
/// `snapshot_seconds`, as an image that expires after `ttl_seconds`, or never.
#[derive(Serialize)]
struct Filling {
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

/// A file of an asset, as a fill's fetch takes it: its `sha256` is the hexadecimal digits alone.
#[derive(Serialize)]
struct Fetched<'a> {
    path: &'a str,
    url: &'a str,
    size: u64,
    sha256: &'a str,
}

fn fill<'a>(run: &'a RunTag, files: &'a AssetFiles) -> Fill<'a> {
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
        // The sandbox waits while its fetch runs and its directory is snapshot, until it is ended.
        args: ["sleep", "infinity"],
        python: FILL_PYTHON,
        cpu_millis: FILL_CPU_MILLIS,
        memory_mib: FILL_MEMORY_MIB,
        timeout_seconds: FILL_TIMEOUT.as_secs(),
        at: FILL_DIR,
        fetch: fetch.map(str::to_owned).into(),
        snapshot_seconds: SNAPSHOT_TIMEOUT.as_secs(),
        // So that the image lasts as long as the machine's record of it.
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
struct Filled {
    id: ImageId,
}
