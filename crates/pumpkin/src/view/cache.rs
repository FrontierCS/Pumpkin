use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use controller_link::record::MUTABLE;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Revision([Option<FileStamp>; MUTABLE.len()]);

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    bytes: u64,
    changed: i64,
    nanos: i64,
}

// A reap can change cleanup without changing the verdict or the log. Metadata
// is a hint for the display cache only. Copy and pruning compare file contents.
impl Revision {
    pub(super) fn read(dir: &Path) -> Option<Self> {
        let mut files = [None; MUTABLE.len()];
        for (slot, name) in files.iter_mut().zip(MUTABLE) {
            let file = match std::fs::metadata(dir.join(name)) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            *slot = Some(FileStamp {
                device: file.dev(),
                inode: file.ino(),
                bytes: file.len(),
                changed: file.ctime(),
                nanos: file.ctime_nsec(),
            });
        }
        Some(Self(files))
    }
}
