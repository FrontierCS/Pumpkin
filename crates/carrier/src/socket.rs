//! The carrier of a container on the gateway's host: it dials a Unix socket of its own
//! ([`SocketDial`]), which identifies it, so nothing is presented.

use std::fs::{self, DirBuilder, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::{io, thread};

use schema::ir::Name;
use schema::sandbox::{SOCKET_NAME, SocketDial};

use crate::{Carried, POLL, Pending, Wait, context};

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

    /// Makes the directory and the socket of the sandbox `name`, which is new, and returns where
    /// the sandbox dials, with its meeting. The socket takes the first connection, whoever makes
    /// it, which identifies the sandbox, so show the directory to that sandbox alone.
    pub fn issue(&self, name: &Name) -> io::Result<(SocketDial, Box<dyn Pending>)> {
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
        let listener = SocketListener::bind(&dir)?;
        Ok((SocketDial { dir }, Box::new(listener)))
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        // Each socket has gone with its meeting, so this removes empty directories, which hold
        // nothing a run needs: a failure to remove them is left unreported.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Dials the socket at `path`, once, as the sandbox's `sandboxd` starts: the gateway listens there
/// from before the sandbox's create.
pub fn dial(path: &Path) -> io::Result<Carried> {
    UnixStream::connect(path).map(Carried::from)
}

#[derive(Debug)]
struct SocketListener {
    listener: UnixListener,
    path: PathBuf,
}

impl SocketListener {
    fn bind(dir: &Path) -> io::Result<Self> {
        let path = dir.join(SOCKET_NAME);
        let bound = File::open(dir)
            .and_then(|handle| {
                let fd = handle.as_raw_fd();
                UnixListener::bind(format!("{OPEN_FILES}/{fd}/{SOCKET_NAME}"))
            })
            .and_then(|listener| {
                // Any user may connect, since a sandbox's user is not the gateway's; only the
                // sandbox can reach `dir`.
                fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
                Ok(listener)
            });
        let listener = bound.map_err(|error| {
            let what = format_args!("the session's socket can't be made at {}", path.display());
            context(what, &error)
        })?;
        Ok(Self { listener, path })
    }
}

impl Pending for SocketListener {
    fn connect(self: Box<Self>, wait: Wait<'_>) -> io::Result<Carried> {
        let path = self.path.display();
        self.listener
            .set_nonblocking(true)
            .map_err(|error| context(format_args!("{path} can't be made non-blocking"), &error))?;
        let stream = loop {
            let awaited = format_args!("a sandbox connected to {path}");
            wait.unstopped(awaited, "its sandbox to connect")?;
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if (wait.left)().is_none() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "no sandbox connected to {path} by the deadline: expected its \
                                 sandbox to connect while the deadline lasts"
                            ),
                        ));
                    }
                    thread::sleep(POLL);
                }
                Err(error) => {
                    let what = format_args!("a connection to {path} can't be accepted");
                    return Err(context(what, &error));
                }
            }
        };
        // The socket goes at once, so that no second connection waits on it while the session
        // opens.
        drop(self);
        Ok(Carried::from(stream))
    }
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        // Removing the socket keeps a second connection out; a socket already gone is fine.
        let _ = fs::remove_file(&self.path);
    }
}
