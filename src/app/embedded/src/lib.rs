use std::env;
use std::fs::{self, File, FileTimes, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use voice::say;

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

const UNBUILT: &str =
    "this `pumpkin` was built without its embedded files: build it with `cargo xtask build`";

const KEY: &str = "key";
const BLESSED: Duration = Duration::from_hours(3652 * 24);
const KEPT: Duration = Duration::from_hours(retention::KEPT_DAYS * 24);

struct Held {
    dir: PathBuf,
    _lock: File,
}

pub fn path(file: Embedded) -> Result<PathBuf, String> {
    static HELD: Mutex<Option<Held>> = Mutex::new(None);
    let mut slot = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let held = match &mut *slot {
        Some(held) => held,
        empty => {
            let Some(digest) = DIGEST else {
                return Err(UNBUILT.to_owned());
            };
            empty.insert(extracted(&cache("install")?, digest)?)
        }
    };
    Ok(held.dir.join(file.name()))
}

pub fn programs() -> impl Iterator<Item = Embedded> {
    let files = Embedded::ALL.into_iter();
    files.filter(|file| file.name().starts_with("pumpkin-"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "POSIX defines HOME, and freedesktop.org's base directory specification XDG_CACHE_HOME"
)]
fn cache(what: &str) -> Result<PathBuf, String> {
    let dir = |variable| {
        let dir = env::var_os(variable).filter(|dir| !dir.is_empty());
        dir.map(PathBuf::from)
    };
    let cache = dir("XDG_CACHE_HOME").filter(|dir| dir.is_absolute());
    let cache = cache.or_else(|| Some(dir("HOME")?.join(".cache")));
    let cache =
        cache.ok_or("HOME is unset or empty: set it, or set XDG_CACHE_HOME to an absolute path")?;
    Ok(cache.join("pumpkin").join(what))
}

pub fn prune() -> Result<(), String> {
    pruned(&cache("install")?, DIGEST.unwrap_or_default())
}

fn extracted(parent: &Path, digest: &str) -> Result<Held, String> {
    let lock = locked(parent, digest)?;
    let dir = parent.join(digest);
    if !untampered(&dir, digest) {
        let removed = match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&dir),
            Ok(_) => fs::remove_file(&dir),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
        removed
            .map_err(|error| format!("removing {} failed: {error}: remove it", dir.display()))?;
        extract(parent, digest, &dir)?;
        if let Err(error) = pruned(parent, digest) {
            say(error);
        }
    }
    match File::open(&dir).and_then(|opened| opened.set_modified(SystemTime::now())) {
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Err(format!("marking {} as used failed: {error}", dir.display()));
        }
        _ => {}
    }
    Ok(Held { dir, _lock: lock })
}

fn locked(parent: &Path, digest: &str) -> Result<File, String> {
    let path = parent.join(format!("{digest}.lock"));
    let failed = |error: io::Error| format!("locking {} failed: {error}", path.display());
    fs::create_dir_all(parent).map_err(failed)?;
    loop {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(failed)?;
        match lock.try_lock_shared() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                say(format_args!(
                    "waiting for {}, which another `pumpkin` holds",
                    path.display()
                ));
                lock.lock_shared().map_err(failed)?;
            }
            Err(TryLockError::Error(error)) => return Err(failed(error)),
        }
        if lock.metadata().map_err(failed)?.nlink() > 0 {
            return Ok(lock);
        }
    }
}

fn untampered(dir: &Path, digest: &str) -> bool {
    let blessed = |name: &str| {
        let modified = fs::metadata(dir.join(name)).and_then(|metadata| metadata.modified());
        modified.is_ok_and(|modified| modified == SystemTime::UNIX_EPOCH + BLESSED)
    };
    Embedded::ALL.iter().all(|file| blessed(file.name()))
        && blessed(KEY)
        && fs::read_to_string(dir.join(KEY)).is_ok_and(|key| key == digest)
}

fn extract(parent: &Path, digest: &str, dir: &Path) -> Result<(), String> {
    let made = tempfile::Builder::new()
        .prefix(&format!("{digest}.tmp."))
        .tempdir_in(parent)
        .map_err(|error| format!("making a directory in {} failed: {error}", parent.display()))?
        .keep();
    written(&made, digest).map_err(|error| {
        format!(
            "extracting the files that `pumpkin` embeds into {} failed: {error}: remove it",
            made.display()
        )
    })?;
    match fs::rename(&made, dir) {
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists
            ) =>
        {
            Err(format!(
                "renaming {} to {} failed: {error}: remove {}",
                made.display(),
                dir.display(),
                made.display()
            ))
        }
        Err(_) => fs::remove_dir_all(&made)
            .map_err(|error| format!("removing {} failed: {error}: remove it", made.display())),
        Ok(()) => Ok(()),
    }
}

fn written(made: &Path, digest: &str) -> io::Result<()> {
    let files = Embedded::ALL.map(|file| (file.name(), file.bytes(), 0o555));
    for (name, bytes, mode) in files.into_iter().chain([(KEY, digest.as_bytes(), 0o444)]) {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(made.join(name))?;
        file.write_all(bytes)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        let blessed = SystemTime::UNIX_EPOCH + BLESSED;
        file.set_times(FileTimes::new().set_accessed(blessed).set_modified(blessed))?;
        file.sync_all()?;
    }
    File::open(made)?.sync_all()
}

fn pruned(parent: &Path, own: &str) -> Result<(), String> {
    let failed =
        |path: &Path, error: io::Error| format!("pruning {} failed: {error}", path.display());
    let entries = match fs::read_dir(parent) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries.map_err(|error| failed(parent, error))?,
    };
    for entry in entries {
        let entry = entry.map_err(|error| failed(parent, error))?;
        let path = entry.path();
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.ends_with(".deleted") {
            fs::remove_dir_all(&path).map_err(|error| failed(&path, error))?;
        } else if name.len() == 64
            && name.bytes().all(|byte| byte.is_ascii_hexdigit())
            && name != own
            && path.is_dir()
        {
            collected(parent, &name).map_err(|error| failed(&path, error))?;
        }
    }
    Ok(())
}

fn collected(parent: &Path, digest: &str) -> io::Result<()> {
    let path = parent.join(format!("{digest}.lock"));
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let dir = parent.join(digest);
    let used = match fs::metadata(&dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        metadata => metadata?.modified()?,
    };
    if !SystemTime::now()
        .duration_since(used)
        .is_ok_and(|age| age >= KEPT)
    {
        return Ok(());
    }
    let deleted = tempfile::Builder::new()
        .suffix(".deleted")
        .tempdir_in(parent)?
        .keep();
    fs::rename(&dir, &deleted)?;
    fs::remove_file(&path)?;
    drop(lock);
    fs::remove_dir_all(&deleted)
}
