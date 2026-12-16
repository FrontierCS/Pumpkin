//! The carrier of a container on the gateway's host: it dials a Unix socket of its own
//! ([`SocketDial`]), which identifies it, so nothing is presented.

use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use schema::ir::Name;
use schema::sandbox::{SOCKET_NAME, SocketDial};

use crate::{Carried, context};

#[cfg(target_os = "linux")]
mod poll;
#[cfg(target_os = "linux")]
pub use poll::Poll;

// Names each file this process holds open by its descriptor's number: a path through one resolves
// as through the file, a directory included. A socket's path holds 107 bytes at most, which a deep
// directory's may pass, while the path below a directory's descriptor is short wherever it is.
const OPEN_FILES: &str = "/proc/self/fd";

/// Gives each sandbox a socket of its own below one directory, which dropping removes.
#[derive(Debug)]
pub struct Sockets {
    dir: PathBuf,
}

impl Sockets {
    /// Makes `dir`, which must not exist yet, in a directory where no other user may rename
    /// entries: one who could would swap `dir` for a directory of their own, where the sockets
    /// would then be issued. Its path may be of any length.
    pub fn create(dir: PathBuf) -> io::Result<Self> {
        DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|error| {
                let what = format_args!("the sockets' directory {} can't be made", dir.display());
                context(what, &error)
            })?;
        Ok(Self { dir })
    }

    pub fn listen(&self, name: &Name) -> io::Result<(SocketDial, SocketListener)> {
        // A name is one path component, neither `.` nor `..`, so each sandbox's directory is
        // directly within this one: none is outside it, and none holds another's.
        let dir = self.dir.join(name.as_str());
        fs::create_dir(&dir).map_err(|error| context(dir.display(), &error))?;
        // Set, not left to the umask, which may take the traverse away. The sandbox's user isn't
        // this one, and may share its group: traversing is all it needs, to reach the socket it
        // knows by name. The run's directory, 0700, keeps every other local user out.
        let traverse = fs::Permissions::from_mode(0o711);
        fs::set_permissions(&dir, traverse).map_err(|error| {
            let what = format_args!("the mode of {} can't be set", dir.display());
            context(what, &error)
        })?;
        let listener = SocketListener::bind(&dir).map_err(|error| {
            let path = dir.join(SOCKET_NAME);
            let what = format_args!("the session's socket can't be made at {}", path.display());
            context(what, &error)
        })?;
        Ok((SocketDial { dir }, listener))
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn dial(path: &Path) -> io::Result<Carried> {
    UnixStream::connect(path).map(Carried::unix)
}

/// Dropping a listener unlinks its path unless the caller took it with [`Self::defer_unlink`].
#[derive(Debug)]
pub struct SocketListener {
    listener: UnixListener,
    path: Option<PathBuf>,
}

impl SocketListener {
    fn bind(dir: &Path) -> io::Result<Self> {
        let handle = File::open(dir)?;
        let fd = handle.as_raw_fd();
        let short = format!("{OPEN_FILES}/{fd}/{SOCKET_NAME}");
        let socket = Self {
            listener: UnixListener::bind(&short)?,
            path: Some(dir.join(SOCKET_NAME)),
        };
        socket.listener.set_nonblocking(true)?;
        // Any user may connect, since a sandbox's user is not the gateway's; only the
        // sandbox can reach `dir`.
        fs::set_permissions(short, fs::Permissions::from_mode(0o666))?;
        Ok(socket)
    }

    /// Transfer responsibility for unlinking the socket to a file worker.
    pub fn defer_unlink(&mut self) -> io::Result<PathBuf> {
        self.path
            .take()
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    pub fn accept(&self) -> io::Result<UnixStream> {
        self.listener.accept().map(|(stream, _)| stream)
    }
}

impl AsFd for SocketListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}
