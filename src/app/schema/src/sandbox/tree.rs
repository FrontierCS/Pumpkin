//! Receive a tree over a sandbox session.

use std::io::{self, Write};
use std::mem;

use super::{Entry, Mode, RelativePath, tree_mode};

#[cfg(unix)]
mod unix;

/// Writes below an existing directory on the local filesystem.
#[cfg(unix)]
pub type Writer = Receiver<std::path::PathBuf>;

/// The most a tree may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// File bytes, in all.
    pub bytes: u64,
    /// Entries, directories included.
    pub entries: u64,
}

impl Limits {
    /// No limit, for trees from the host, which decides what it sends.
    pub const NONE: Self = Self {
        bytes: u64::MAX,
        entries: u64::MAX,
    };
}

/// How a destination applies permission bits to new entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modes {
    /// Preserve the sandbox owner's requested permissions regardless of the umask.
    Exact,
    /// Let the receiving host's umask narrow the permissions.
    Umasked,
}

/// Create each entry under an existing parent. Creating missing parents would let a sender
/// exceed the entry limit with a single path.
///
/// The gateway treats `NotFound`, `NotADirectory` and `AlreadyExists` on creation as
/// path conflicts in the incoming tree. Reserve `InvalidData` for malformed frames.
pub trait Destination {
    /// Writes must reach the destination without a final flush.
    type File: Write;

    /// Create a directory or leave an existing directory unchanged.
    fn directory(&mut self, path: &RelativePath, mode: Mode, policy: Modes) -> io::Result<()>;

    /// Create a writable file, failing if the path is taken.
    fn file(&mut self, path: &RelativePath, mode: Mode, policy: Modes) -> io::Result<Self::File>;
}

/// Receives one tree. A malformed frame yields [`io::ErrorKind::InvalidData`] and exceeding
/// a limit yields [`io::ErrorKind::FileTooLarge`]. Any error ends the transfer.
#[derive(Debug)]
pub struct Receiver<D: Destination> {
    destination: D,
    limits: Limits,
    modes: Modes,
    bytes: u64,
    entries: u64,
    next: Next<D::File>,
}

#[derive(Debug)]
enum Next<F> {
    Entry,
    Data {
        file: F,
        path: RelativePath,
        due: u64,
    },
    Failed,
}

impl<D: Destination> Receiver<D> {
    pub fn new(destination: D, limits: Limits, modes: Modes) -> Self {
        Self {
            destination,
            limits,
            modes,
            bytes: 0,
            entries: 0,
            next: Next::Entry,
        }
    }

    /// Starts an entry after the previous file's last byte.
    pub fn entry(&mut self, entry: &Entry) -> io::Result<()> {
        self.take().complete()?;
        if self.entries == self.limits.entries {
            return Err(over_limit(format!(
                "the tree has more than {} entries",
                self.limits.entries
            )));
        }
        self.entries += 1;
        self.next = match entry {
            Entry::Dir { path, mode } => {
                // The receiver needs to fill the directory and remove it after a failed transfer.
                let mode = tree_mode(mode.bits() | 0o700);
                self.destination
                    .directory(path, mode, self.modes)
                    .map_err(|error| at(path, &error))?;
                Next::Entry
            }
            Entry::File { path, size, mode } => {
                if *size > self.limits.bytes - self.bytes {
                    return Err(over_limit(format!(
                        "the tree's files hold more than {} bytes",
                        self.limits.bytes
                    )));
                }
                self.bytes += size;
                let file = self
                    .destination
                    .file(path, *mode, self.modes)
                    .map_err(|error| at(path, &error))?;
                if *size == 0 {
                    Next::Entry
                } else {
                    Next::Data {
                        file,
                        path: path.clone(),
                        due: *size,
                    }
                }
            }
        };
        Ok(())
    }

    /// Writes a nonempty frame within the current file's declared size.
    pub fn data(&mut self, bytes: &[u8]) -> io::Result<()> {
        let next = self.take();
        if bytes.is_empty() {
            return Err(invalid(
                "file data is empty: send at least one byte in each frame",
            ));
        }
        let Next::Data {
            mut file,
            path,
            due,
        } = next
        else {
            return Err(invalid(
                "file data arrived outside a file: send it after a file entry",
            ));
        };
        let len = bytes.len() as u64;
        if len > due {
            return Err(invalid(
                "file data runs past the file's size: send exactly the size given",
            ));
        }
        file.write_all(bytes).map_err(|error| at(&path, &error))?;
        self.next = if len == due {
            Next::Entry
        } else {
            Next::Data {
                file,
                path,
                due: due - len,
            }
        };
        Ok(())
    }

    /// Accepts the end only after every entry was written in full.
    pub fn finish(self) -> io::Result<()> {
        self.next.complete()
    }

    // A failed write can leave an unknown prefix on disk. Only a successful frame may advance.
    fn take(&mut self) -> Next<D::File> {
        mem::replace(&mut self.next, Next::Failed)
    }
}

impl<F> Next<F> {
    fn complete(self) -> io::Result<()> {
        match self {
            Self::Entry => Ok(()),
            Self::Data { due, .. } => Err(invalid(format!(
                "a file ended {due} bytes short: send all of its bytes before the next part"
            ))),
            Self::Failed => Err(invalid("the tree transfer has already failed")),
        }
    }
}

fn at(path: &RelativePath, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{path}: {error}"))
}

fn over_limit(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, message)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
