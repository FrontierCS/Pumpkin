//! Commands share the last controller lookup. After waiting for the repair lock,
//! check whether another command already found an address or reported a failure.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read as _, Write as _};
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stdx::Context as _;

use super::{Address, Name, locked};

// A burst of commands should share a failed lookup until the next retry.
const FAILURE_KEPT: Duration = controller_link::retry::AGAIN[1];

// Existing workspaces store EC2 locations as an untagged pair of instance and address.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum Located {
    Ec2 { instance: String, address: IpAddr },
    Address(Address),
}

pub struct Location {
    dir: PathBuf,
}

pub struct Found {
    pub at: Located,
    // Holding the old inode lets us detect a new lookup even if the address stayed the same.
    file: File,
}

impl Found {
    fn same_file(&self, other: &Self, path: &Path) -> Result<bool, String> {
        let inode = |file: &File| {
            file.metadata()
                .map(|stat| (stat.dev(), stat.ino()))
                .context(path.display())
        };
        Ok(inode(&self.file)? == inode(&other.file)?)
    }
}

impl Location {
    pub fn new(dir: PathBuf) -> Result<Self, String> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .context(dir.display())?;
        Ok(Self { dir })
    }

    pub fn find(
        &self,
        name: &Name,
        locate: impl FnOnce() -> Result<Located, String>,
    ) -> Result<Found, String> {
        match self.cached()? {
            Some(found) => Ok(found),
            None => self.refresh(name, None, locate),
        }
    }

    pub fn repair(
        &self,
        name: &Name,
        previous: &Found,
        locate: impl FnOnce() -> Result<Located, String>,
    ) -> Result<Found, String> {
        self.refresh(name, Some(previous), locate)
    }

    fn found(&self) -> Result<Option<Found>, String> {
        let path = self.dir.join("found");
        let Some(mut file) = open(&path)? else {
            return Ok(None);
        };
        let mut json = Vec::new();
        file.read_to_end(&mut json).context(path.display())?;
        Ok(serde_json::from_slice(&json)
            .ok()
            .map(|at| Found { at, file }))
    }

    fn refresh(
        &self,
        name: &Name,
        previous: Option<&Found>,
        locate: impl FnOnce() -> Result<Located, String>,
    ) -> Result<Found, String> {
        let _lock = self.lock(name)?;
        if let Some(found) = self.cached()?
            && !matches!(previous, Some(old) if old.same_file(&found, &self.dir.join("found"))?)
        {
            return Ok(found);
        }
        let at = match locate() {
            Ok(at) => at,
            Err(error) => {
                self.write("failed", error.as_bytes())?;
                return Err(error);
            }
        };
        let json = serde_json::to_vec(&at).context("encoding the controller's location")?;
        let file = self.write("found", &json)?;
        let failed = self.dir.join("failed");
        match fs::remove_file(&failed) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => result.context(failed.display())?,
        }
        Ok(Found { at, file })
    }

    fn cached(&self) -> Result<Option<Found>, String> {
        let path = self.dir.join("failed");
        if let Some(mut failed) = open(&path)? {
            let modified = failed
                .metadata()
                .and_then(|metadata| metadata.modified())
                .context(path.display())?;
            if modified.elapsed().is_ok_and(|age| age < FAILURE_KEPT) {
                let mut error = String::new();
                failed.read_to_string(&mut error).context(path.display())?;
                return Err(error);
            }
        }
        self.found()
    }

    pub fn failed(&self, name: &Name, found: &Found, error: &str) -> Result<(), String> {
        let _lock = self.lock(name)?;
        if let Some(now) = self.found()?
            && now.same_file(found, &self.dir.join("found"))?
        {
            self.write("failed", error.as_bytes())?;
        }
        Ok(())
    }

    fn lock(&self, name: &Name) -> Result<File, String> {
        locked(
            &self.dir.join("lock"),
            format_args!("waiting for another command, which is reaching controller `{name}`"),
        )
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<File, String> {
        let mut aside = tempfile::NamedTempFile::new_in(&self.dir).context(self.dir.display())?;
        aside.write_all(bytes).context(aside.path().display())?;
        let file = self.dir.join(name);
        aside.persist(&file).context(file.display())
    }
}

fn open(path: &Path) -> Result<Option<File>, String> {
    match File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some).context(path.display()),
    }
}
