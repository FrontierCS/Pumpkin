//! The `tar` archive of the build that a client installs on its controller.

use std::fs;
use std::path::PathBuf;

use stdx::Context as _;

const BLOCK: usize = 512;

/// A ustar archive of `files`, each an archive name and its source path, each mode 0600.
///
/// # Panics
///
/// If a name is over 100 bytes, which a ustar header holds at most.
pub(crate) fn archive(files: &[(&str, PathBuf)]) -> Result<Vec<u8>, String> {
    let mut archive = Vec::new();
    for (name, path) in files {
        let holds = fs::read(path).context(path.display())?;
        archive.extend_from_slice(&header(name, 0o600, holds.len() as u64));
        archive.extend_from_slice(&holds);
        archive.resize(archive.len().next_multiple_of(BLOCK), 0);
    }
    // Two blocks of zeros end it.
    archive.resize(archive.len() + 2 * BLOCK, 0);
    Ok(archive)
}

/// The ustar header of a file `name` of `mode` and `size_bytes`, owned by user and group 0, last
/// changed at time 0.
///
/// # Panics
///
/// If `name` is over 100 bytes, which a ustar header holds at most.
fn header(name: &str, mode: u32, size_bytes: u64) -> [u8; BLOCK] {
    assert!(name.len() <= 100, "a ustar name holds 100 bytes at most");
    let mut header = [0; BLOCK];
    header[..name.len()].copy_from_slice(name.as_bytes());
    // Its mode, owner, group, size and time, each a field of octal digits that a NUL ends.
    let numbers = [
        (100, format!("{mode:07o}")),
        (108, format!("{:07o}", 0)),
        (116, format!("{:07o}", 0)),
        (124, format!("{size_bytes:011o}")),
        (136, format!("{:011o}", 0)),
    ];
    for (at, number) in numbers {
        header[at..at + number.len()].copy_from_slice(number.as_bytes());
    }
    // A regular file, of the ustar format, whose checksum is the sum of the header's bytes, its
    // own counted as spaces.
    header[156] = b'0';
    header[257..265].copy_from_slice(b"ustar\x0000");
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().copied().map(u32::from).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    header
}
