//! No mount keeps an asset that an image holds, so the role must have no right to a directory above
//! it, by which it could put another in its place. Below `/tmp` it couldn't, but the asset's layer
//! would make `/tmp` root's alone.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::{fs, io};

use schema::ir::User;
use stdx::Context as _;

use crate::RoleUser;
use crate::flags::Clear;

pub fn clear(Clear { user, path: paths }: &Clear) -> Result<(), String> {
    let RoleUser(user) = user;
    for path in paths {
        for dir in path.ancestors().skip(1) {
            if writable(dir, *user).context(dir.display())? {
                return Err(format!(
                    "{} can't be filled, as the image has {} as a link, or lets the role's user write \
                     to it: have that directory be root's alone, or hold an asset at another path",
                    path.display(),
                    dir.display()
                ));
            }
        }
        removed(path).context(format_args!("removing the image's own {}", path.display()))?;
    }
    Ok(())
}

fn writable(dir: &Path, user: User) -> io::Result<bool> {
    let found = match fs::symlink_metadata(dir) {
        // The copy of the asset makes it, as root's.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    let of_group = u32::from(found.gid() == user.gid.get()) * 0o020;
    let writable = found.mode() & (0o002 | of_group) != 0;
    Ok(found.is_symlink() || found.uid() == user.uid.get() || writable)
}

fn removed(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        _ => fs::remove_file(path),
    }
}
