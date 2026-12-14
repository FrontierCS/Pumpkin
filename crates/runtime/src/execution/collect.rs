//! The owner chooses each collection's directory within the sandbox record.
//! Only a complete tree can supply bytes to a waiting body.

use std::io::{self, Read};
use std::mem;
use std::path::{Path, PathBuf};

use schema::sandbox::tree::{self, Modes, Receiver};
use schema::sandbox::{Entry, RelativePath, log_dir, out_dir, pumpkin_dir};
use schema::workflow::Workflow;
use stdx::Context;

use super::{Collection, Reply, Which};
use crate::sandbox::PUMPKIN;

pub(super) trait Destination: Clone {
    type Tree: tree::Destination;

    /// Make missing parents, but the tree's root itself must be new.
    fn directory(&mut self, path: &Path) -> Result<Self::Tree, String>;
    /// Read at most `RESULT_MAX_BYTES + 1` so a capture can detect an oversized result.
    fn readback(&mut self, path: &Path) -> Result<Vec<u8>, String>;
    fn staged(&self, path: &Path) -> io::Result<Box<dyn Read>>;
    fn discard(&self, root: &Path) -> io::Result<()>;
}

pub(super) fn receive_entry(
    tree: &mut Receiver<impl tree::Destination>,
    entry: &Entry,
) -> io::Result<()> {
    tree.entry(entry).map_err(|error| match error.kind() {
        // In a fresh tree only earlier entries can cause a path conflict.
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::AlreadyExists => {
            io::Error::new(io::ErrorKind::InvalidData, error)
        }
        _ => error,
    })
}

pub(super) struct Collector<D: Destination> {
    destination: D,
    root: PathBuf,
    transfer: Transfer<D::Tree>,
}

enum Transfer<T: tree::Destination> {
    Idle,
    Receiving {
        tree: Receiver<T>,
        read: Option<PathBuf>,
    },
    // A local write failure or a quota ends this collect only. Drain the rest
    // of its stream so the sandbox can still answer later requests.
    Draining(String),
}

impl<D: Destination> Collector<D> {
    pub(super) fn new(destination: D, which: Which, workflow: &Workflow) -> Self {
        Self {
            destination,
            root: PathBuf::from(which.record_dir(workflow)),
            transfer: Transfer::Idle,
        }
    }

    pub(super) fn begin(&mut self, collection: &Collection) -> Result<(), String> {
        if !matches!(self.transfer, Transfer::Idle) {
            self.transfer = Transfer::Idle;
            return Err("a collection is already in progress".into());
        }
        let root = self.root.join(collection.into.as_str());
        let destination = self.destination.directory(&root)?;
        self.transfer = Transfer::Receiving {
            tree: Receiver::new(destination, collection.limits, Modes::Umasked),
            read: collection
                .read
                .as_ref()
                .map(|file| root.join(file.as_str())),
        };
        Ok(())
    }

    pub(super) fn entry(&mut self, entry: Entry) -> Result<(), String> {
        self.write(move |tree| receive_entry(tree, &entry))
    }

    pub(super) fn data(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write(|tree| tree.data(bytes))
    }

    fn write(
        &mut self,
        write: impl FnOnce(&mut Receiver<D::Tree>) -> io::Result<()>,
    ) -> Result<(), String> {
        let tree = match &mut self.transfer {
            Transfer::Idle => return Err("the sandbox sent a tree outside a collection".into()),
            Transfer::Draining(_) => return Ok(()),
            Transfer::Receiving { tree, .. } => tree,
        };
        if let Err(error) = write(tree) {
            if error.kind() == io::ErrorKind::InvalidData {
                self.transfer = Transfer::Idle;
                return Err(format!("the sandbox sent a malformed tree: {error}"));
            }
            self.transfer = Transfer::Draining(error.to_string());
        }
        Ok(())
    }

    pub(super) fn end(&mut self) -> Result<Reply, String> {
        let (tree, read) = match mem::replace(&mut self.transfer, Transfer::Idle) {
            Transfer::Idle => return Err("no collection is in progress".into()),
            Transfer::Draining(why) => return Ok(Reply::Failed(why)),
            Transfer::Receiving { tree, read } => (tree, read),
        };
        tree.finish().context("the sandbox sent a malformed tree")?;
        let bytes = read
            .map(|path| self.destination.readback(&path))
            .transpose();
        Ok(bytes.map_or_else(Reply::Failed, Reply::Collected))
    }

    pub(super) fn failed(&mut self) {
        self.transfer = Transfer::Idle;
    }
}

pub(super) fn out() -> Collection {
    directory(out_dir())
}

pub(super) fn log() -> Collection {
    directory(log_dir())
}

fn directory(into: RelativePath) -> Collection {
    Collection {
        path: pumpkin_dir().join(&into),
        into,
        limits: PUMPKIN,
        read: None,
    }
}
