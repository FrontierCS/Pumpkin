use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use stdx::time::Virtual;

use crate::sandbox::PUMPKIN;

pub(crate) trait Storage {
    type File;
    fn now(&self) -> Duration;
    fn create(&self, name: &str) -> io::Result<Self::File>;
    fn append(&self, file: &mut Self::File, bytes: &[u8]) -> io::Result<()>;
    fn prepare_items(&self) -> io::Result<()>;
    fn item(&mut self, number: u64, digest: &str, text: String) -> io::Result<()>;
    fn queue_sync(self, parts: impl Iterator<Item = Self::File>);
}

// Only one request can start between log appends. Bound its new item
// descriptors independently of request and response files from other streams.
pub(super) fn reserve_item(count: &mut usize) -> io::Result<()> {
    const MAX_NEW_ITEMS: usize = 64;
    if *count >= MAX_NEW_ITEMS {
        return Err(io::Error::other("keeping the request whole"));
    }
    *count += 1;
    Ok(())
}

#[derive(Default)]
pub(crate) struct Memory {
    pub(crate) files: BTreeMap<PathBuf, Vec<u8>>,
    bytes: u64,
}

impl Memory {
    // Give the simulated model record as much space as a collected tree.
    fn total_with(&self, bytes: usize) -> io::Result<u64> {
        let total = self.bytes.saturating_add(bytes as u64);
        if total > PUMPKIN.bytes {
            return Err(io::Error::other("the simulated model record is full"));
        }
        Ok(total)
    }

    fn insert(&mut self, path: PathBuf, bytes: Vec<u8>) -> io::Result<()> {
        if self.files.len() as u64 >= PUMPKIN.entries {
            return Err(io::Error::other(
                "the simulated model record has too many files",
            ));
        }
        self.bytes = self.total_with(bytes.len())?;
        self.files.insert(path, bytes);
        Ok(())
    }
}

pub(super) struct Simulated {
    pub(super) clock: Virtual,
    pub(super) files: Rc<RefCell<Memory>>,
    pub(super) items: usize,
}

impl Storage for Simulated {
    type File = PathBuf;

    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn create(&self, name: &str) -> io::Result<PathBuf> {
        let path = PathBuf::from(format!("model/{name}"));
        let mut memory = self.files.borrow_mut();
        if memory.files.contains_key(&path) {
            return Err(io::Error::other("the model file already exists"));
        }
        memory.insert(path.clone(), Vec::new())?;
        Ok(path)
    }

    fn append(&self, path: &mut PathBuf, bytes: &[u8]) -> io::Result<()> {
        let mut memory = self.files.borrow_mut();
        let total = memory.total_with(bytes.len())?;
        let file = memory
            .files
            .get_mut(path)
            .ok_or_else(|| io::Error::other("the simulated model file is missing"))?;
        file.extend_from_slice(bytes);
        memory.bytes = total;
        Ok(())
    }

    fn prepare_items(&self) -> io::Result<()> {
        Ok(())
    }

    fn item(&mut self, _: u64, digest: &str, text: String) -> io::Result<()> {
        let path = PathBuf::from(format!("model/items/{digest}"));
        let mut memory = self.files.borrow_mut();
        if !memory.files.contains_key(&path) {
            reserve_item(&mut self.items)?;
            memory.insert(path, text.into_bytes())?;
        }
        Ok(())
    }

    fn queue_sync(self, _: impl Iterator<Item = PathBuf>) {}
}
