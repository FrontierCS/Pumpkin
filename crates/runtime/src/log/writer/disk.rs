use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use stdx::Context;
use stdx::time::Clock as _;

use super::{AssetPublished, Encoder, Sink, Storage};
use crate::record::{self, Payload};
use crate::{Durable, Host};

pub(crate) type Log<'h, H> = Encoder<Disk<'h, H>>;

pub(crate) struct Disk<'h, H: Host> {
    log: Writer<'h, H>,
    clock: H::Clock,
}

struct Writer<'h, H> {
    file: File,
    host: &'h H,
    payloads: PathBuf,
}

impl<H: Host> Storage for Disk<'_, H> {
    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn sink(&mut self) -> &mut impl Sink {
        &mut self.log
    }
}

impl<H: Host> Sink for Writer<'_, H> {
    fn store(&mut self, payload: Payload) -> Result<(), String> {
        payload.store(
            &self.payloads,
            |path| match fs::symlink_metadata(path) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error).context(path.display()),
            },
            record::disk_steps(self.host),
        )
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.host.sync(&self.file, Durable::Data)
    }

    fn size(&self) -> io::Result<u64> {
        self.file.metadata().map(|metadata| metadata.len())
    }

    fn truncate(&mut self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }
}

impl<'h, H: Host> Encoder<Disk<'h, H>> {
    /// `published` waits for [`start`](Self::start), as `run_started` is the log's first line.
    pub(crate) fn create(
        host: &'h H,
        clock: H::Clock,
        dir: &Path,
        published: Vec<AssetPublished>,
    ) -> Result<Self, String> {
        let path = dir.join("log.jsonl");
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&path)
            .context(path.display())?;
        let payloads = dir.join("payloads");
        fs::create_dir(&payloads).context(payloads.display())?;
        let log = Writer {
            file,
            host,
            payloads,
        };
        Ok(Self::new(path, Disk { log, clock }, published))
    }

    pub(crate) fn writer(&self) -> io::Result<impl Sink + use<'h, H>> {
        let log = &self.storage.log;
        Ok(Writer {
            file: log.file.try_clone()?,
            host: log.host,
            payloads: log.payloads.clone(),
        })
    }
}
