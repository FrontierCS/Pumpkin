use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

pub struct File {
    pub variant: &'static str,
    pub name: &'static str,
}

/// Each is an executable.
pub const FILES: [File; 3] = [
    File {
        variant: "Sandboxd",
        name: "sandboxd",
    },
    File {
        variant: "Docker",
        name: "pumpkin-docker",
    },
    File {
        variant: "Buildifier",
        name: "buildifier",
    },
];

const FORM: &[u8] = b"pumpkin-embedded/2\0";

pub fn digest(files: &[(&str, &[u8])]) -> String {
    let mut sha256 = Sha256::new();
    sha256.update(FORM);
    for (name, bytes) in files {
        sha256.update((name.len() as u64).to_le_bytes());
        sha256.update(name.as_bytes());
        sha256.update((bytes.len() as u64).to_le_bytes());
        sha256.update(bytes);
    }
    let mut hex = String::new();
    for byte in sha256.finalize() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
