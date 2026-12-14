//! A verified image manifest pins the config that identifies its platform.

use std::fmt;

use schema::ir::{Image, Sha256Digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub mod build;

/// Accepted single-platform image manifest media types (OCI and Docker schema 2).
pub const MANIFEST_TYPES: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

/// A target image platform (`<os>/<architecture>`), such as `linux/amd64`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    os: String,
    architecture: String,
}

impl Platform {
    /// Linux on x86-64 (`linux/amd64`), the only architecture static `sandboxd` is built for.
    pub fn sandboxd() -> Self {
        Self {
            os: "linux".to_owned(),
            architecture: "amd64".to_owned(),
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { os, architecture } = self;
        write!(f, "{os}/{architecture}")
    }
}

impl TryFrom<String> for Platform {
    type Error = String;

    fn try_from(platform: String) -> Result<Self, Self::Error> {
        let valid_part = |part: &str| {
            !part.is_empty()
                && part.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
        };
        let Some((os, architecture)) = platform.split_once('/') else {
            return Err(format!(
                "`{}` is not a platform: give `<os>/<architecture>`, such as `linux/amd64`",
                platform.escape_debug()
            ));
        };
        if !valid_part(os) || !valid_part(architecture) {
            return Err(format!(
                "`{}` is not a platform: give `<os>/<architecture>`, such as `linux/amd64`",
                platform.escape_debug()
            ));
        }
        Ok(Self {
            os: os.to_owned(),
            architecture: architecture.to_owned(),
        })
    }
}

impl Serialize for Platform {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

pub struct Config<'a> {
    registry: &'a str,
    repository: &'a str,
    image: &'a Image,
    digest: Image,
}

pub fn manifest<'a>(
    registry: &'a str,
    repository: &'a str,
    image: &'a Image,
    media: Option<&str>,
    bytes: &[u8],
) -> Result<Config<'a>, String> {
    let actual = digest(bytes);
    if actual.as_str() != image.as_str() {
        return Err(format!(
            "`{registry}/{repository}@{image}` body hashed to {}, not {image}",
            actual.as_str()
        ));
    }
    if let Some(kind) = media
        && !MANIFEST_TYPES.contains(&kind)
    {
        return Err(not_single_manifest(image, kind));
    }
    let manifest: OciManifest = serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "manifest `{repository}@{image}` from registry `{registry}` is not valid JSON: {error}"
        )
    })?;
    if let Some(kind) = manifest.media_type.as_deref()
        && !MANIFEST_TYPES.contains(&kind)
    {
        return Err(not_single_manifest(image, kind));
    }
    if manifest.manifests.is_some() {
        return Err(not_single_manifest(
            image,
            "application/vnd.oci.image.index.v1+json",
        ));
    }
    let descriptor = manifest.config.ok_or_else(|| {
        format!("manifest `{repository}@{image}` from registry `{registry}` has no `config.digest`")
    })?;
    let digest = Image::try_from(descriptor.digest.clone()).map_err(|error| {
        format!("manifest `{repository}@{image}` from registry `{registry}` has invalid config digest `{}`: {error}", descriptor.digest)
    })?;
    Ok(Config {
        registry,
        repository,
        image,
        digest,
    })
}

impl Config<'_> {
    pub fn digest(&self) -> &Image {
        &self.digest
    }

    pub fn check(&self, bytes: &[u8], platform: &Platform, runs: &str) -> Result<(), String> {
        let actual = digest(bytes);
        let Self {
            registry,
            repository,
            image,
            digest,
        } = self;
        if actual.as_str() != digest.as_str() {
            return Err(format!(
                "config blob `{registry}/{repository}@{digest}` hashed to {}, not {digest}",
                actual.as_str()
            ));
        }
        let config: ImageConfig = serde_json::from_slice(bytes).map_err(|error| {
            format!("config blob `{digest}` of `{repository}@{image}` in registry `{registry}` is not valid image config JSON: {error}")
        })?;
        if config.os != platform.os || config.architecture != platform.architecture {
            return Err(format!(
                "{image} is an image for {}/{}, but {runs} {platform}: name an image for {platform}",
                config.os, config.architecture
            ));
        }
        Ok(())
    }
}

fn digest(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}

#[derive(Deserialize)]
struct OciManifest {
    #[serde(rename = "mediaType")]
    media_type: Option<String>,
    manifests: Option<serde_json::Value>,
    config: Option<OciDescriptor>,
}

#[derive(Deserialize)]
struct OciDescriptor {
    digest: String,
}

#[derive(Deserialize)]
struct ImageConfig {
    os: String,
    architecture: String,
}

fn not_single_manifest(image: &Image, media_type: &str) -> String {
    format!(
        "{image} names an `{media_type}`, not an image's manifest: name an image built for one \
         platform with no attestation, as by `buildctl build --opt attest:provenance=false`, whose ID is its \
         manifest's digest"
    )
}
