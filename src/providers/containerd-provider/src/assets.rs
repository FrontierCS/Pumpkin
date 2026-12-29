use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::mem::DropGuard;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{io, thread};

use http_client::http::{Request, StatusCode, Uri, header};
use http_client::live::{Body, send_https};
use http_client::redirect;
use provider::{AssetDigest, AssetRef, Assets, PublishError, PublishedAsset};
use schema::ir::{AssetFile, AssetFiles, Sha256Digest};
use stdx::{Context as _, Deadline};

const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// Bounds a trickling server while admitting ~70 GiB at 10 MiB/s.
const FETCH_TIMEOUT: Duration = Duration::from_hours(2);

const MAX_REDIRECTS: u32 = 40;

/// Content-addressed local cache of verified, read-only asset directories shared across processes.
#[derive(Debug)]
pub struct AssetCache {
    dir: PathBuf,
    tls: tls::Client,
}

impl AssetCache {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            tls: tls::Client::web_pki(),
        }
    }

    fn get(&self, url: &str, by: Deadline) -> io::Result<Body> {
        let mut uri: Uri = url.parse().map_err(io::Error::other)?;
        for _ in 0..=MAX_REDIRECTS {
            let left = by.remaining().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("the fetch took over {FETCH_TIMEOUT:?}"),
                )
            })?;
            let request = Request::get(uri.clone())
                .body(Vec::new())
                .map_err(io::Error::other)?;
            let response = send_https(request, &self.tls, left, STALL_TIMEOUT)?;
            match response.status() {
                status if status.is_success() => return Ok(response.into_body()),
                StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT => {
                    let location = response
                        .headers()
                        .get(header::LOCATION)
                        .and_then(|header| header.to_str().ok())
                        .ok_or_else(|| io::Error::other("asset redirect lacks a valid Location"))?;
                    uri = redirect(&uri, location)?;
                }
                status => return Err(io::Error::other(format!("HTTP {status}"))),
            }
        }
        Err(io::Error::other(format!(
            "exceeded {MAX_REDIRECTS} asset redirects"
        )))
    }

    fn fetch(&self, staging: &Path, file: &AssetFile, by: Deadline) -> Result<(), String> {
        let AssetFile {
            path,
            url,
            size,
            sha256,
        } = file;
        let to = staging.join(path.as_str());
        let dir = to.parent().unwrap_or(staging);
        fs::create_dir_all(dir).context(dir.display())?;
        let failed =
            |error: &dyn std::fmt::Display| format!("fetching `{path}` from {url} failed: {error}");
        let body = self.get(url.as_str(), by).map_err(|error| failed(&error))?;
        let mut written = File::create_new(&to).context(to.display())?;
        let mut hashed = stdx::sha256::Writer::new(&mut written);
        // Read one extra byte to detect oversized responses.
        let fetched = body
            .copy_to(&mut hashed, size.saturating_add(1))
            .map_err(|error| failed(&error))?;
        if fetched != *size {
            let held = if fetched > *size {
                format!("holds more than its {size} bytes")
            } else {
                format!("ends after {fetched} of its {size} bytes")
            };
            return Err(format!(
                "`{path}` from {url} {held}: give the size of the file that the URL serves"
            ));
        }
        let found = Sha256Digest::from(hashed.finish());
        if found != *sha256 {
            return Err(format!(
                "`{path}` from {url} has the SHA-256 {found}, not the pinned {sha256}: give the \
                 SHA-256 of the file that the URL serves"
            ));
        }
        written.sync_all().context(to.display())?;
        // Defense-in-depth alongside the read-only bind mount.
        let read_only = fs::set_permissions(&to, Permissions::from_mode(0o444));
        read_only.context(to.display())
    }
}

impl Assets for AssetCache {
    fn publish_asset(
        &self,
        digest: &AssetDigest,
        files: &AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError> {
        let entry = self.dir.join(digest.hex());
        let Some(reference) = entry.to_str().map(|entry| AssetRef::from(entry.to_owned())) else {
            return Err(format!(
                "{} isn't UTF-8, as the engine's API takes a path: keep the workspace at a path \
                 of UTF-8",
                entry.display()
            )
            .into());
        };
        let made = DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&self.dir);
        made.context(self.dir.display())?;
        let lock = self.dir.join(format!(".{}.lock", digest.hex()));
        // Declared before `staging`, so held until that is removed.
        let _lock = locked(&lock, interrupted)?;
        // Re-check under the lock in case a concurrent publish finished first.
        if fs::exists(&entry).context(entry.display())? {
            return Ok(PublishedAsset {
                reference,
                fetched: false,
            });
        }
        let staging = self.dir.join(format!(".{}.part", digest.hex()));
        let staging = DropGuard::new(staging, |dir| {
            let _ = remove(&dir);
        });
        // Clean up any partial staging directory left by a crashed lock holder.
        match remove(&staging) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            removed => removed.context(format_args!("removing {}", staging.display()))?,
        }
        let by = Deadline::after(FETCH_TIMEOUT);
        let mut dirs = BTreeSet::new();
        for file in files.as_slice() {
            self.fetch(&staging, file, by)?;
            let below = Path::new(file.path.as_str()).ancestors().skip(1);
            dirs.extend(below.map(|dir| staging.join(dir)));
        }
        for dir in &dirs {
            let read_only = fs::set_permissions(dir, Permissions::from_mode(0o555));
            read_only.context(dir.display())?;
            sync(dir)?;
        }
        let renamed = fs::rename(&*staging, &entry);
        renamed.context(format_args!(
            "renaming {} to {}",
            staging.display(),
            entry.display()
        ))?;
        sync(&self.dir)?;
        Ok(PublishedAsset {
            reference,
            fetched: true,
        })
    }
}

// Check as often as the runtime checks for signals while waiting on its inbox.
const POLL: Duration = Duration::from_millis(50);

/// Locks an asset's file for the life of the returned descriptor. Leaves the lock file in place
/// so every publisher, including one already waiting, locks the same inode.
/// Serializes the publishes of one asset across runs on this machine.
fn locked(path: &Path, interrupted: &dyn Fn() -> bool) -> Result<File, PublishError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .context(path.display())?;
    // The driver's signal handler restarts blocking system calls. Bazel polls its file lock,
    // and gofrs/flock checks for cancellation between nonblocking attempts:
    // https://github.com/bazelbuild/bazel/blob/a765dc177f48efb4c9e1b980609b838c9ba27f42/src/main/cpp/blaze_util_posix.cc#L695-L776
    // https://github.com/gofrs/flock/blob/bfec60bb026171031050af631b6dec974f14e9fa/flock.go#L139-L169
    while !stdx::slots::try_lock(&file, path, interrupted)? {
        thread::sleep(POLL);
    }
    Ok(file)
}

// Restores write bits before removing a tree that `publish_asset` made 0555.
fn remove(root: &Path) -> io::Result<()> {
    let mut dirs = Vec::from([root.to_owned()]);
    while let Some(dir) = dirs.pop() {
        fs::set_permissions(&dir, Permissions::from_mode(0o755))?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    fs::remove_dir_all(root)
}

fn sync(dir: &Path) -> Result<(), String> {
    let synced = File::open(dir).and_then(|dir| dir.sync_all());
    synced.context(format_args!("syncing {}", dir.display()))
}

#[cfg(test)]
mod tests;
