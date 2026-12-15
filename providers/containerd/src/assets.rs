use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use containerd::READ_ONLY_TMP;
use provider::{AssetDigest, AssetRef, Assets, Publication, PublishError, PublishedAsset};
use schema::ir::{AssetFiles, AssetPath};
use stdx::Context as _;

/// Content-addressed local cache of verified, read-only asset directories shared across processes.
#[derive(Debug)]
pub struct AssetCache {
    dir: PathBuf,
    tls: tls::Client,
}

impl AssetCache {
    /// Creates a cache in `dir` trusting Web PKI roots.
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            tls: tls::Client::web_pki(),
        }
    }

    /// Creates a cache in `dir` trusting only the DER-encoded `root` certificate.
    pub fn trusting(dir: &Path, root: Vec<u8>) -> io::Result<Self> {
        Ok(Self {
            dir: dir.to_owned(),
            tls: tls::Client::trusting_der([root])?,
        })
    }
}

impl Assets for AssetCache {
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        containerd::asset_path(path).map_err(|reason| {
            format!("{reason}: hold the asset at another path, such as one below `{READ_ONLY_TMP}`")
        })
    }

    fn publish_asset<'a>(
        &'a self,
        digest: &AssetDigest,
        files: &'a AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Publication<'a>, PublishError> {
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
        let lock = provider::lock_asset(&lock, interrupted)?;
        // Re-check under the lock in case a concurrent publish finished first.
        if fs::exists(&entry).context(entry.display())? {
            return Ok(Publication::Ready(PublishedAsset {
                reference,
                fetched: false,
            }));
        }
        let staging = Staging {
            dir: self.dir.join(format!(".{}.part", digest.hex())),
            _lock: lock,
        };
        // Clean up any partial staging directory left by a crashed lock holder.
        match remove(&staging.dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            removed => removed.context(format_args!("removing {}", staging.dir.display()))?,
        }
        let download = provider::Download::new(&self.tls, interrupted);
        let mut dirs = BTreeSet::new();
        for file in files.as_slice() {
            let to = staging.dir.join(file.path.as_str());
            let dir = to.parent().unwrap_or(&staging.dir);
            fs::create_dir_all(dir).context(dir.display())?;
            let mut written = File::create_new(&to).context(to.display())?;
            download.fetch(file, &mut written)?;
            written.sync_all().context(to.display())?;
            fs::set_permissions(&to, Permissions::from_mode(0o444)).context(to.display())?;
            let below = Path::new(file.path.as_str()).ancestors().skip(1);
            dirs.extend(below.map(|dir| staging.dir.join(dir)));
        }
        for dir in &dirs {
            let read_only = fs::set_permissions(dir, Permissions::from_mode(0o555));
            read_only.context(dir.display())?;
            sync(dir)?;
        }
        let renamed = fs::rename(&staging.dir, &entry);
        renamed.context(format_args!(
            "renaming {} to {}",
            staging.dir.display(),
            entry.display()
        ))?;
        sync(&self.dir)?;
        Ok(Publication::Ready(PublishedAsset {
            reference,
            fetched: true,
        }))
    }
}

// Drop removes `dir` before releasing `_lock`.
struct Staging {
    dir: PathBuf,
    _lock: File,
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = remove(&self.dir);
    }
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
