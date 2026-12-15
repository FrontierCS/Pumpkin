//! BuildKit writes blobs before it publishes a manifest. Abandoned blobs
//! survive a builder crash but are never evidence of a completed build.

use std::collections::BTreeMap;

use oci::{MANIFEST_TYPES, Platform};
use schema::ir::{Image, Sha256Digest};
use serde_json::json;
use sha2::{Digest as _, Sha256};

#[derive(Default)]
pub(super) struct Store {
    blobs: BTreeMap<Image, Vec<u8>>,
    staged: BTreeMap<Sha256Digest, Image>,
    manifests: BTreeMap<Image, Vec<u8>>,
}

pub(super) fn digest(bytes: &[u8]) -> Image {
    let hash = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)));
    Image::try_from(hash.as_str().to_owned()).unwrap()
}

impl Store {
    pub(super) fn upload(&mut self, build: &Sha256Digest) {
        let config = json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {"Labels": {"build": build}},
            "rootfs": {"type":"layers", "diff_ids":[]}
        });
        let mut bytes = serde_json::to_vec(&config).unwrap();
        // A short read still parses. Only the digest distinguishes these bytes.
        bytes.push(b'\n');
        let id = digest(&bytes);
        self.blobs.insert(id.clone(), bytes);
        if let Some(previous) = self.staged.insert(build.clone(), id.clone()) {
            assert_eq!(previous, id);
        }
    }

    pub(super) fn publish(&mut self, build: &Sha256Digest) -> Image {
        let blob = self.staged.remove(build).unwrap();
        let manifest = json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPES[0],
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": blob,
                "size": self.blobs[&blob].len()
            },
            "layers": []
        });
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let image = digest(&bytes);
        assert!(self.manifests.insert(image.clone(), bytes).is_none());
        image
    }

    pub(super) fn verify(&self, image: &Image, fault: Option<Fault>) -> Result<(), String> {
        let bytes = &self.manifests[image];
        let body = match fault {
            Some(Fault::Missing) => return Err(format!("registry has no manifest {image}")),
            Some(Fault::Manifest) => &bytes[..bytes.len() - 1],
            _ => bytes.as_slice(),
        };
        let config = oci::manifest("sim", "roles", image, Some(MANIFEST_TYPES[0]), body)?;
        let bytes = &self.blobs[config.digest()];
        let body = if fault == Some(Fault::Config) {
            &bytes[..bytes.len() - 1]
        } else {
            bytes
        };
        config.check(body, &Platform::sandboxd(), "sandboxes run")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(super) enum Fault {
    Missing,
    Manifest,
    Config,
}

impl Fault {
    pub(super) fn expected(self) -> &'static str {
        match self {
            Self::Missing => "no manifest",
            Self::Manifest => "body hashed to",
            Self::Config => "config blob",
        }
    }
}
