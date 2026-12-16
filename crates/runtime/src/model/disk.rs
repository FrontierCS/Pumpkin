use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use super::Storage;
use crate::{Durable, Host};

pub(crate) struct Directory<'a, H> {
    host: &'a H,
    dir: PathBuf,
}

impl<'a, H: Host> Directory<'a, H> {
    pub(crate) fn new(host: &'a H, record: &Path) -> Self {
        Self {
            host,
            dir: record.join("model"),
        }
    }
}

impl<H: Host> Storage for Directory<'_, H> {
    type File = File;

    fn create(&mut self, name: &Path) -> io::Result<File> {
        let path = self.dir.join(name);
        match File::create_new(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.dir)?;
                File::create_new(&path)
            }
            result => result,
        }
    }

    fn append(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }

    fn prepare_items(&mut self) -> io::Result<()> {
        fs::create_dir_all(self.dir.join("items"))
    }

    fn exists(&self, name: &Path) -> io::Result<bool> {
        self.dir.join(name).try_exists()
    }

    fn link(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(self.dir.join(from), self.dir.join(to))
    }

    fn remove(&mut self, name: &Path) -> io::Result<()> {
        fs::remove_file(self.dir.join(name))
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        self.host.sync(file, Durable::Data)
    }
}
