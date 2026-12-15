//! The assets that the provider's sandboxes hold. Each is an image of Modal's that a fill made. A
//! fill's sandbox fetches an asset's files, checks each one's size and SHA-256, and snapshots them.
//!
//! Each machine fills its own images, rather than sharing one by a name on Modal. Anyone with the
//! workspace's token could point such a name at an image of other files, and no create checks the
//! files it mounts. The machine records each image's id ([`Fills`]) and fills a digest once,
//! however many runs publish it at once.

use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use provider::command::{Operations, Output, Pending};
use provider::{
    AssetDigest, AssetRef, Assets, Created, Publication, PublishError, PublishedAsset, RunTag,
};
use schema::ir::{AssetFile, AssetFiles, AssetPath, Name, Sha256Digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stdx::{Context as _, Deadline};

use crate::Modal;
use crate::create::{self, ImageId};
use crate::helper::{self, ASK_TIMEOUT, EXPECTED, Helper, Request};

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

#[derive(Serialize, Deserialize)]
struct Cached {
    id: String,
    began: SystemTime,
}

impl Record<'_> {
    fn image(&self) -> Result<Option<ImageId>, String> {
        let path = self.dir.join(&self.name);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("reading {} failed: {error}", path.display())),
        };
        // Bare IDs refer to snapshots created without expiry.
        let id = if let Ok(entry) = serde_json::from_str::<Cached>(&text) {
            if !entry.began.elapsed().is_ok_and(|age| age < REFRESH_AFTER) {
                return Ok(None);
            }
            entry.id
        } else {
            text
        };
        Ok(ImageId::try_from(id).ok())
    }

    // If the process dies, the rename leaves the earlier id or this one whole. Nothing syncs the
    // record, so a machine's crash can leave it empty or missing, which `image` counts as none.
    fn record(&self, entry: &Cached) -> Result<(), String> {
        let bytes = serde_json::to_vec(entry).context("encoding the cached asset")?;
        let part = self.dir.join(format!(".{}.part", self.name));
        fs::write(&part, bytes).context(part.display())?;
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
    /// the machine has ended. A failed fill publishes no cache entry.
    fn publish_asset<'a>(
        &'a self,
        digest: &AssetDigest,
        files: &'a AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Publication<'a>, PublishError> {
        let helper = &self.commands.helper;
        let how = filling();
        let record = self.fills.lock(digest, &how, interrupted)?;
        if let Some(image) = record.image()? {
            let request = Request::Held {
                image: image.as_str(),
            };
            if helper.publish::<bool>(
                &request,
                Deadline::after(ASK_TIMEOUT),
                EXPECTED,
                interrupted,
            )? {
                return Ok(Publication::Ready(PublishedAsset {
                    reference: AssetRef::from(image),
                    fetched: false,
                }));
            }
        }
        Ok(Publication::Fill(Box::new(Fill {
            began: SystemTime::now(),
            helper,
            record,
            how,
            files: fetched(files),
        })))
    }
}

impl provider::Fill for Fill<'_> {
    fn cache(self: Box<Self>, reference: &AssetRef) -> Result<(), String> {
        self.record.record(&Cached {
            id: reference.as_str().to_owned(),
            began: self.began,
        })
    }

    fn operations(&self) -> &dyn Operations {
        self.helper
    }

    fn start(
        &self,
        run: &RunTag,
        name: &Name,
        began: Duration,
    ) -> Pending<'_, Result<AssetRef, String>> {
        let request = Request::StartFill {
            run: run.as_str(),
            name: name.as_str(),
            sandbox: &self.how.sandbox,
        };
        self.helper.start(
            &request,
            began,
            began.saturating_add(ASK_TIMEOUT),
            began.saturating_add(CALL_TIMEOUT),
            Fetch {
                run: run.clone(),
                name: name.clone(),
                fill: self,
            },
        )
    }
}

struct Fetch<'a> {
    run: RunTag,
    name: Name,
    fill: &'a Fill<'a>,
}

impl helper::Setup for Fetch<'_> {
    type Ready = AssetRef;

    fn request<'a>(&'a self, id: &'a str) -> Request<'a> {
        Request::Fill {
            run: self.run.as_str(),
            name: self.name.as_str(),
            id,
            download: &self.fill.how.download,
            files: &self.fill.files,
        }
    }

    fn finish(&self, _: Created, output: Output) -> Result<AssetRef, String> {
        let expected = format!(
            "expected the fill to end within {} s: a server that serves slowly can't finish its \
             fetch within {} s, so run it again later",
            CALL_TIMEOUT.as_secs(),
            FETCH_TIMEOUT.as_secs()
        );
        let Filled { id } = helper::answer("fill", output, &expected)?;
        Ok(AssetRef::from(id))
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

// Large snapshots need longer than the SDK's 55 seconds. Keep its 30-day
// retention, reserving the last day for a run. Measure age from before
// the fetch so a slow release cannot make the image look newer.
// https://github.com/modal-labs/modal-client/blob/e8a24c8e304766d1b3b6905f297e3f43d08e1d93/py/modal/sandbox/_sandbox.py#L863-L877
const SNAPSHOT_TIMEOUT: Duration = Duration::from_mins(10);
const REFRESH_AFTER: Duration = Duration::from_hours(29 * 24);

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

struct Fill<'a> {
    began: SystemTime,
    how: Filling,
    record: Record<'a>,
    helper: &'a Helper,
    files: Vec<Fetched<'a>>,
}

// The trailing null preserves cache keys for permanent snapshots. Only
// `sandbox` and `download` go to the helper.
#[derive(Serialize)]
struct Filling {
    #[serde(flatten)]
    sandbox: Sandbox,
    #[serde(flatten)]
    download: Download,
    ttl_seconds: (),
}

#[derive(Serialize)]
pub(super) struct Sandbox {
    args: [&'static str; 2],
    python: &'static str,
    cpu_millis: u64,
    memory_mib: u64,
    timeout_seconds: u64,
}

#[derive(Serialize)]
pub(super) struct Download {
    at: &'static str,
    fetch: Vec<String>,
    snapshot_seconds: u64,
}

/// A file of an asset, as a fill's fetch takes it: its `sha256` is the hexadecimal digits alone.
#[derive(Serialize)]
pub(super) struct Fetched<'a> {
    path: &'a str,
    url: &'a str,
    size: u64,
    sha256: &'a str,
}

fn fetched(files: &AssetFiles) -> Vec<Fetched<'_>> {
    (files.as_slice().iter())
        .map(|file| {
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
        })
        .collect()
}

fn filling() -> Filling {
    let fetch = [
        "python3",
        "-I",
        "-c",
        FETCH,
        FILL_DIR,
        &FETCH_TIMEOUT.as_secs().to_string(),
        &STALL_TIMEOUT.as_secs().to_string(),
    ];
    Filling {
        sandbox: Sandbox {
            args: ["sleep", "infinity"],
            python: FILL_PYTHON,
            cpu_millis: FILL_CPU_MILLIS,
            memory_mib: FILL_MEMORY_MIB,
            timeout_seconds: FILL_TIMEOUT.as_secs(),
        },
        download: Download {
            at: FILL_DIR,
            fetch: fetch.map(str::to_owned).into(),
            snapshot_seconds: SNAPSHOT_TIMEOUT.as_secs(),
        },
        ttl_seconds: (),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filled {
    id: ImageId,
}
