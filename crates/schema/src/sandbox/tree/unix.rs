use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use super::{Destination, Mode, Modes, RelativePath};

impl Destination for PathBuf {
    type File = File;

    fn directory(&mut self, path: &RelativePath, mode: Mode, policy: Modes) -> io::Result<()> {
        let target = self.join(path.as_str());
        match DirBuilder::new().mode(mode.bits()).create(&target) {
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) =>
            {
                Ok(())
            }
            Ok(()) if policy == Modes::Exact => {
                fs::set_permissions(target, Permissions::from_mode(mode.bits()))
            }
            result => result,
        }
    }

    fn file(&mut self, path: &RelativePath, mode: Mode, policy: Modes) -> io::Result<File> {
        // The open handle remains writable even if the requested mode is read-only.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode.bits())
            .open(self.join(path.as_str()))?;
        if policy == Modes::Exact {
            file.set_permissions(Permissions::from_mode(mode.bits()))?;
        }
        Ok(file)
    }
}
