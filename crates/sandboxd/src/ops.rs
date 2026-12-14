use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;

use schema::sandbox::{CONTROL_SOCKET, MAX_OP_PAYLOAD_BYTES};
use stdx::Context;

use crate::sys;

pub(crate) fn listen() -> Result<UnixListener, String> {
    let socket = Path::new(CONTROL_SOCKET);
    let Some(dir) = socket.parent() else {
        unreachable!(
            "the control socket {CONTROL_SOCKET} has no directory, though it is an absolute \
             path to a file in one"
        )
    };
    // Made with no more than the mode, then set to it, since a umask may take bits from the
    // first but not the second.
    DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .and_then(|()| fs::set_permissions(dir, Permissions::from_mode(0o700)))
        .map_err(|error| {
            format!(
                "the control socket's directory {} can't be made: {error}: expected nothing \
                 there yet, in a directory this user can write to",
                dir.display()
            )
        })?;
    UnixListener::bind(socket).context(CONTROL_SOCKET)
}

pub(crate) fn payload(body: &[u8]) -> Result<Box<dyn Read>, String> {
    let path = Path::new(OsStr::from_bytes(body));
    // A relative path would be read from `sandboxd`'s working directory, not the caller's.
    if !path.is_absolute() {
        return Err(format!(
            "`{}` is not an absolute path: send the payload file's absolute path",
            path.display()
        ));
    }
    let file = sys::open_regular(path, OpenOptions::new().read(true))?;
    if file.metadata().context(path.display())?.len() > MAX_OP_PAYLOAD_BYTES {
        return Err(format!(
            "{} holds more than {MAX_OP_PAYLOAD_BYTES} bytes: send at most that",
            path.display()
        ));
    }
    Ok(Box::new(file))
}
