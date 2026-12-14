use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use super::files::reserve_item;
use super::{Captured, Recording, Storage};
use crate::Clock;

pub(crate) fn polled(
    record: &Path,
    number: u64,
    clock: impl Clock + 'static,
    pending: Pending,
) -> Box<dyn Captured> {
    let written = Polled {
        number,
        pending,
        items: 0,
    };
    let storage = Directory::new(record, clock, written);
    Box::new(Recording::open(storage, number))
}

struct Directory<C> {
    clock: C,
    dir: PathBuf,
    items: PathBuf,
    written: Polled,
}

pub(crate) struct Written {
    number: u64,
    pub(crate) file: File,
}

impl Written {
    pub(crate) fn failure(&self, error: &io::Error) -> crate::Entry {
        crate::Entry::Note(format!(
            "model request {} wasn't kept whole: syncing it failed: {error}",
            self.number
        ))
    }
}

#[derive(Default, Clone)]
pub(crate) struct Pending(Rc<RefCell<Vec<Written>>>);

impl Pending {
    pub(crate) fn take(&self) -> Vec<Written> {
        self.0.take()
    }
}

struct Polled {
    number: u64,
    pending: Pending,
    items: usize,
}

impl<C> Directory<C> {
    fn new(record: &Path, clock: C, written: Polled) -> Self {
        let dir = record.join("model");
        Self {
            clock,
            items: dir.join("items"),
            dir,
            written,
        }
    }
}

impl<C: Clock> Storage for Directory<C> {
    type File = File;

    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn create(&self, name: &str) -> io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        File::create_new(self.dir.join(name))
    }

    fn append(&self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }

    fn prepare_items(&self) -> io::Result<()> {
        fs::create_dir_all(&self.items)
    }

    fn item(&mut self, number: u64, digest: &str, text: String) -> io::Result<()> {
        let path = self.items.join(digest);
        if path.try_exists()? {
            return Ok(());
        }
        reserve_item(&mut self.written.items)?;
        // Concurrent exchanges can keep the same item. Link only a complete file,
        // without replacing the first one to reach the digest's name.
        let partial = self.items.join(format!(".{number}.partial"));
        let mut file = File::create_new(&partial)?;
        let linked = file
            .write_all(text.as_bytes())
            .and_then(|()| fs::hard_link(&partial, &path));
        let removed = fs::remove_file(&partial);
        match linked {
            Ok(()) => self.written.item(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        removed
    }

    fn queue_sync(self, parts: impl Iterator<Item = File>) {
        for file in parts {
            self.written.item(file);
        }
    }
}

impl Polled {
    fn item(&self, file: File) {
        self.pending.0.borrow_mut().push(Written {
            number: self.number,
            file,
        });
    }
}
