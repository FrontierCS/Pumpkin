//! The controller's store of the files that clients sent: admitting each, and its prune.
//!
//! The store holds a blob as `<sha256>`, 0444, and its executable copy as `<sha256>.x`, 0555, as
//! links share their file's mode. A job's tree is of hard links to them. A sender owns the partial
//! file's lock while it appends. Admission and collection take the store's lock, `LOCK`, so a
//! digest names only checked bytes.
//!
//! `retention::store` decides which of its files go. The prune observes the store and removes
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use controller_protocol::link::store::{Missing, PutAnswer};
use controller_protocol::manifest::{self, Blob, Manifest};
use schema::ir::Sha256Digest;
use stdx::Context as _;
use voice::say;

pub const MANIFESTS: &str = "manifests";

pub const INCOMING: &str = "incoming";

/// Held while admitting a blob or collecting the store.
const LOCK: &str = "lock";

fn lock(store: &Path) -> Result<File, String> {
    let path = store.join(LOCK);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .context(path.display())?;
    file.lock().context(path.display())?;
    Ok(file)
}

fn partial(store: &Path, digest: &Sha256Digest) -> PathBuf {
    store.join(INCOMING).join(format!("{}.part", digest.hex()))
}

/// Refreshes the manifest before listing its missing blobs, under the lock that a prune takes.
pub fn lacks(store: &Path, digest: &Sha256Digest, text: &[u8]) -> Result<Vec<Missing>, String> {
    if manifest::sha256(text) != *digest {
        return Err(
            "the manifest that arrived differs from its digest: send the task again".to_owned(),
        );
    }
    let manifest = Manifest::parse(text)?;
    let directory = store.join(MANIFESTS);
    let incoming = store.join(INCOMING);
    for dir in [&directory, &incoming] {
        fs::create_dir_all(dir).context(dir.display())?;
    }
    let path = directory.join(digest.hex());
    let mut staged = tempfile::NamedTempFile::new_in(&incoming).context(incoming.display())?;
    staged.write_all(text).context(path.display())?;
    staged
        .as_file()
        .set_permissions(Permissions::from_mode(0o444))
        .context(path.display())?;
    let _lock = lock(store)?;
    staged.persist(&path).context(path.display())?;
    let mut lacking = BTreeMap::new();
    for (_, entry) in manifest.files() {
        if !lacked(store, entry)? {
            continue;
        }
        let part = partial(store, &entry.digest);
        let held_bytes = match fs::metadata(&part) {
            Ok(metadata) => metadata.len().min(entry.size_bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error).context(part.display()),
        };
        lacking.insert(
            entry.digest.clone(),
            Missing {
                digest: entry.digest.clone(),
                size_bytes: entry.size_bytes,
                held_bytes,
            },
        );
    }
    Ok(lacking.into_values().collect())
}

fn lacked(store: &Path, entry: &Blob) -> Result<bool, String> {
    let blob = store.join(entry.digest.hex());
    if blob.try_exists().context(blob.display())? {
        return Ok(false);
    }
    if entry.executable {
        let copy = store.join(format!("{}.x", entry.digest.hex()));
        return Ok(!copy.try_exists().context(copy.display())?);
    }
    Ok(true)
}

/// A job may start once its entire tree is available. Renew its manifest under the prune's lock
/// so its blobs stay available until the job makes its hard links.
pub fn required(store: &Path, tree: &Sha256Digest) -> Result<(), String> {
    let _held = lock(store)?;
    let path = store.join(MANIFESTS).join(tree.hex());
    let file = File::open(&path).context(path.display())?;
    let mut text = Vec::new();
    (&file).read_to_end(&mut text).context(path.display())?;
    for (name, entry) in Manifest::parse(&text)?.files() {
        if lacked(store, entry)? {
            return Err(format!(
                "the controller lacks the blob for `{name}`: send the task again"
            ));
        }
    }
    file.set_modified(std::time::SystemTime::now())
        .context(path.display())
}

fn still_named(file: &File, path: &Path) -> Result<bool, String> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.ino() == file.metadata().context(path.display())?.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context(path.display()),
    }
}

/// Appends the body starting at `from` and admits the whole blob once its digest agrees.
/// A cut leaves each complete frame for the next sender.
pub fn put(
    store: &Path,
    digest: &Sha256Digest,
    from: u64,
    size: u64,
    body: &mut impl Read,
) -> Result<PutAnswer, String> {
    let path = partial(store, digest);
    let blob = store.join(digest.hex());
    let mut file = {
        let held = lock(store)?;
        if blob.try_exists().context(blob.display())? {
            return Ok(PutAnswer::Stored);
        }
        // A sender killed between chmod and rename leaves a verified, read-only partial.
        if fs::metadata(&path).is_ok_and(|meta| meta.permissions().readonly()) {
            fs::set_permissions(&path, Permissions::from_mode(0o600)).context(path.display())?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .context(path.display())?;
        match file.try_lock() {
            Ok(()) => file,
            Err(TryLockError::Error(error)) => return Err(error).context(path.display()),
            Err(TryLockError::WouldBlock) => {
                // Keep reading so the racing sender's pipe can advance while the owner uploads.
                drop(held);
                io::copy(body, &mut io::sink()).context(path.display())?;
                file.lock().context(path.display())?;
                let _held = lock(store)?;
                return Ok(if blob.try_exists().context(blob.display())? {
                    PutAnswer::Stored
                } else {
                    PutAnswer::OffsetChanged
                });
            }
        }
    };
    let held = file.seek(SeekFrom::End(0)).context(path.display())?;
    if held < from {
        return Ok(PutAnswer::OffsetChanged);
    }
    // Another sender may have extended the partial since Lacks. Keep its prefix even if this
    // sender is cut while it repeats bytes.
    let overlap = held.min(size) - from;
    io::copy(&mut body.by_ref().take(overlap), &mut io::sink()).context(path.display())?;
    io::copy(body, &mut file).context(path.display())?;
    file.rewind().context(path.display())?;
    let (hash, bytes) = stdx::sha256::read(&file).context(path.display())?;
    let matches = bytes == size && Sha256Digest::from(hash) == *digest;
    let _held = lock(store)?;
    // An operator or a recovery tool may replace the partial. The rename would then admit a file
    // whose bytes the digest check never read.
    if !still_named(&file, &path)? {
        return Ok(PutAnswer::OffsetChanged);
    }
    if !matches {
        fs::remove_file(&path).context(path.display())?;
        return Ok(PutAnswer::NotItsDigest);
    }
    file.set_permissions(Permissions::from_mode(0o444))
        .context(path.display())?;
    fs::rename(&path, &blob).context(blob.display())?;
    Ok(PutAnswer::Stored)
}

fn referenced(text: &[u8]) -> Result<BTreeSet<Sha256Digest>, String> {
    let manifest = Manifest::parse(text)?;
    Ok(manifest
        .files()
        .map(|(_, blob)| blob.digest.clone())
        .collect())
}

/// Removes the files of `store` that `retention::store` picks, under the store's lock. They are
/// the manifests and the partial blobs in `incoming/` that expired, and the blobs that no tree
/// links and no manifest names.
///
/// It leaves a partial blob that an upload holds. It says why it keeps every blob when a manifest
/// can't be read.
pub fn collect(store: &Path) -> Result<(), String> {
    let now = SystemTime::now();
    let expired = |path: &Path, metadata: &fs::Metadata| {
        let modified = metadata.modified().context(path.display())?;
        Ok::<_, String>(retention::store::expired(modified, now))
    };
    let path = store.join(LOCK);
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path);
    let lock = match lock {
        Ok(lock) => lock,
        // No store yet, as no client has sent this controller anything.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context(path.display()),
    };
    lock.lock().context(path.display())?;
    let mut manifests = Vec::new();
    for (path, metadata) in files(&store.join(MANIFESTS))? {
        if expired(&path, &metadata)? {
            removed(&path)?;
            continue;
        }
        let referenced = referenced(&fs::read(&path).context(path.display())?);
        manifests.push(referenced.map_err(|error| format!("{}: {error}", path.display())));
    }
    for (path, metadata) in files(&store.join(INCOMING))? {
        if expired(&path, &metadata)? {
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context(path.display()),
            };
            match file.try_lock() {
                // A live upload may have waited for a frame since before the cutoff.
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => return Err(error).context(path.display()),
                Ok(()) => removed(&path)?,
            }
        }
    }
    let named = match retention::store::named(manifests) {
        Ok(named) => named,
        Err(unread) => {
            say(format_args!(
                "{unread}; so the prune keeps every blob of the store, which it may name"
            ));
            return Ok(());
        }
    };
    let mut blobs = Vec::new();
    for (path, metadata) in files(store)? {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        // A blob, or its copy at 0555; not the store's lock.
        let Some(digest) = Sha256Digest::from_hex(name.trim_suffix(".x")) else {
            continue;
        };
        let links_count = metadata.nlink();
        blobs.push(retention::store::Blob {
            path,
            digest,
            links_count,
        });
    }
    for blob in retention::store::unlinked(&blobs, &named) {
        removed(&blob.path)?;
    }
    Ok(())
}

fn files(dir: &Path) -> Result<Vec<(PathBuf, fs::Metadata)>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry.context(dir.display())?.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            // Moved since it was listed, as a start moves a copy to run out of `incoming/`.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context(path.display()),
        };
        if metadata.is_file() {
            files.push((path, metadata));
        }
    }
    Ok(files)
}

/// Removes the file `path`, unless it is gone, as a start may move it at once.
fn removed(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error).context(path.display()),
        _ => Ok(()),
    }
}
