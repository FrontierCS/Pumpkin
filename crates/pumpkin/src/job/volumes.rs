//! Controller volume layout and disk usage.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::{fs, io};

use controller_protocol::link::HealthDisks;
use engine::prune::Disk;
use stdx::Context as _;

const ENGINE_VOLUME: &str = "/srv/engine";

/// [`ENGINE_VOLUME`] confirmed to be mounted on its own filesystem.
pub(crate) struct EngineMount {
    path: PathBuf,
    dev: u64,
}

impl EngineMount {
    pub(crate) fn detect() -> Result<Option<Self>, String> {
        let path = Path::new(ENGINE_VOLUME);
        let engine_meta = match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => meta,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context(path.display()),
        };
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        let parent_meta = fs::metadata(parent).context(parent.display())?;
        Ok((engine_meta.dev() != parent_meta.dev()).then(|| Self {
            path: path.to_owned(),
            dev: engine_meta.dev(),
        }))
    }

    pub(crate) fn scratch(&self) -> PathBuf {
        self.path.join("scratch")
    }
}

/// Whether engine data shares `home`'s filesystem or lives on a separate mount.
pub(crate) enum Volumes {
    Shared {
        home: PathBuf,
    },
    Split {
        home: PathBuf,
        engine: EngineMount,
        scratch: Option<PathBuf>,
    },
}

impl Volumes {
    pub(crate) fn discover(home: &Path) -> Result<Self, String> {
        let Some(engine) = EngineMount::detect()? else {
            return Ok(Self::Shared {
                home: home.to_owned(),
            });
        };
        let home_meta = fs::metadata(home).context(home.display())?;
        if engine.dev == home_meta.dev() {
            return Ok(Self::Shared {
                home: home.to_owned(),
            });
        }
        let scratch = engine.scratch();
        let scratch = scratch.is_dir().then_some(scratch);
        Ok(Self::Split {
            home: home.to_owned(),
            engine,
            scratch,
        })
    }

    pub(crate) fn home(&self) -> &Path {
        match self {
            Self::Shared { home } | Self::Split { home, .. } => home,
        }
    }

    fn engine_path(&self) -> &Path {
        match self {
            Self::Shared { home } => home,
            Self::Split { engine, .. } => &engine.path,
        }
    }

    pub(crate) fn staging_dir(&self) -> Option<&Path> {
        match self {
            Self::Shared { .. } => None,
            Self::Split { scratch, .. } => scratch.as_deref(),
        }
    }

    pub(crate) fn sweep_scratch(&self) {
        if let Some(scratch) = self.staging_dir() {
            engine::sweep_dir(scratch);
        }
    }

    pub(crate) fn engine_disk(&self) -> Result<Disk, String> {
        disk(self.engine_path())
    }

    pub(crate) fn health_disks(&self) -> Result<HealthDisks, String> {
        match self {
            Self::Shared { home } => Ok(HealthDisks::Shared(disk(home)?)),
            Self::Split { home, engine, .. } => Ok(HealthDisks::Split {
                records: disk(home)?,
                engine: disk(&engine.path)?,
            }),
        }
    }
}

fn disk(path: &Path) -> Result<Disk, String> {
    let stat = rustix::fs::statvfs(path).context(path.display())?;
    let unit = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    Ok(Disk {
        size_bytes: stat.f_blocks.saturating_mul(unit),
        free_bytes: stat.f_bavail.saturating_mul(unit),
    })
}
