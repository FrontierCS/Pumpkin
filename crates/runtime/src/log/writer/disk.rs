use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use stdx::Context;
use stdx::time::Clock as _;

use super::{AssetPublished, Encoder, Storage};
use crate::{Durable, Host};

pub(crate) type Log<'h, H> = Encoder<Disk<'h, H>>;

pub(crate) struct Disk<'h, H: Host> {
    file: File,
    host: &'h H,
    clock: H::Clock,
}

impl<H: Host> Storage for Disk<'_, H> {
    fn now(&self) -> Duration {
        self.clock.now()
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
        Ok(Self::new(path, Disk { file, host, clock }, published))
    }

    pub(crate) fn handle(&self) -> &File {
        &self.storage.file
    }
}
