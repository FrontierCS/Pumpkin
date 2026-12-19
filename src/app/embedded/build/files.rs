use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

pub(crate) enum Source {
    Package,
    Buildifier,
    ModalHelper,
}

pub(crate) struct File {
    pub(crate) variant: &'static str,
    pub(crate) name: &'static str,
    pub(crate) mode: u32,
    pub(crate) source: Source,
}

pub(crate) const FILES: [File; 5] = [
    File {
        variant: "Sandboxd",
        name: "sandboxd",
        mode: 0o555,
        source: Source::Package,
    },
    File {
        variant: "Ec2Boot",
        name: "ec2-boot",
        mode: 0o555,
        source: Source::Package,
    },
    File {
        variant: "Buildifier",
        name: "buildifier",
        mode: 0o555,
        source: Source::Buildifier,
    },
    File {
        variant: "ModalHelper",
        name: "pumpkin-modal.py",
        mode: 0o444,
        source: Source::ModalHelper,
    },
    File {
        variant: "ModalLock",
        name: "pumpkin-modal.py.lock",
        mode: 0o444,
        source: Source::ModalHelper,
    },
];

const FORM: &[u8] = b"pumpkin-embedded/1\0";

impl File {
    pub(crate) fn path(&self, built: &Path, helper: &Path) -> PathBuf {
        match self.source {
            Source::Package | Source::Buildifier => built.join(self.name),
            Source::ModalHelper => helper.join(self.name),
        }
    }
}

pub(crate) fn digest(files: &[(&str, u32, &[u8])]) -> String {
    let mut sha256 = Sha256::new();
    sha256.update(FORM);
    for (name, mode, bytes) in files {
        sha256.update((name.len() as u64).to_le_bytes());
        sha256.update(name.as_bytes());
        sha256.update(mode.to_le_bytes());
        sha256.update((bytes.len() as u64).to_le_bytes());
        sha256.update(bytes);
    }
    let mut hex = String::new();
    for byte in sha256.finalize() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
