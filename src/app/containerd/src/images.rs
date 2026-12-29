use std::collections::BTreeMap;
use std::path::Path;

use schema::ir::AbsolutePath;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;

use crate::Platform;
use crate::containers::has_snapshot;
use crate::proto::{
    self, DeleteImageRequest, Empty, GetImageRequest, GetImageResponse, ListImagesRequest,
    ListImagesResponse, ReadContentRequest, ReadContentResponse,
};
use crate::transport::{CALL_TIMEOUT, GrpcCode, Session, format_status};

/// Accepted single-platform image manifest media types (OCI and Docker schema 2).
pub const MANIFEST_MEDIA_TYPES: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

const MAX_JSON_BLOB_BYTES: usize = 4 << 20;

const PATH_IMAGES_GET: &str = "/containerd.services.images.v1.Images/Get";
const PATH_IMAGES_LIST: &str = "/containerd.services.images.v1.Images/List";
const PATH_IMAGES_DELETE: &str = "/containerd.services.images.v1.Images/Delete";
const PATH_CONTENT_READ: &str = "/containerd.services.content.v1.Content/Read";

/// Resolved metadata for a single-platform OCI image in containerd's store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub name: String,
    pub digest: String,
    pub platform: Platform,
    /// OCI `ChainID`, used as the `overlayfs` parent snapshot key.
    pub chain_id: String,
    pub env: Vec<String>,
    pub working_dir: AbsolutePath,
    pub labels: BTreeMap<String, String>,
    /// Combined byte size of manifest, config, and layer blobs.
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedImage {
    pub name: String,
    pub digest: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub labels: BTreeMap<String, String>,
}

/// Computes the OCI image `ChainID` for an ordered slice of uncompressed layer `diff_ids`.
///
/// Follows OCI image-spec: empty slice yields `""`, one layer yields that digest verbatim, and
/// each subsequent layer hashes `sha256(parent + " " + diff_id)`.
/// Computes the OCI layer `ChainID` from ordered `rootfs.diff_ids`:
/// <https://github.com/opencontainers/image-spec/blob/4feed4a6674e59d301b9294f187ac46acb2de99f/config.md#L33-L47>.
fn chain_id<S: AsRef<str>>(diff_ids: &[S]) -> String {
    let Some((first, rest)) = diff_ids.split_first() else {
        return String::new();
    };
    let mut current = first.as_ref().to_owned();
    for layer in rest {
        let mut hasher = Sha256::new();
        hasher.update(current.as_bytes());
        hasher.update(b" ");
        hasher.update(layer.as_ref().as_bytes());
        let digest = hasher.finalize();
        current = format!("sha256:{}", hex_lower(&digest));
    }
    current
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[derive(Deserialize)]
struct ManifestJson {
    config: ManifestDescriptor,
    #[serde(default)]
    layers: Vec<ManifestDescriptor>,
}

#[derive(Deserialize)]
struct ManifestDescriptor {
    digest: String,
    #[serde(default)]
    size: i64,
}

#[derive(Deserialize)]
struct ImageConfigJson {
    os: String,
    architecture: String,
    #[serde(default)]
    variant: Option<String>,
    rootfs: RootfsJson,
    #[serde(default)]
    config: RuntimeConfigJson,
}

#[derive(Deserialize)]
struct RootfsJson {
    #[serde(default)]
    diff_ids: Vec<String>,
}

#[derive(Default, Deserialize)]
struct RuntimeConfigJson {
    #[serde(rename = "Env", default)]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir", default)]
    working_dir: Option<String>,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

pub fn get_image(socket: &Path, namespace: &str, name: &str) -> Result<Option<ImageInfo>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("getting image `{name}`"), &status))?;
    get_image_on(&mut session, name, deadline)
}

pub fn get_unpacked_image(
    socket: &Path,
    namespace: &str,
    name: &str,
) -> Result<Option<ImageInfo>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("getting image `{name}`"), &status))?;
    let Some(info) = get_image_on(&mut session, name, deadline)? else {
        return Ok(None);
    };
    if_unpacked(&mut session, info, deadline)
}

/// Asks for the snapshot of all its layers, as containerd's own client does:
/// <https://github.com/containerd/containerd/blob/4c315d1b6e22360ebab31214e9e4302f503988df/client/image.go#L208-L227>.
fn if_unpacked(
    session: &mut Session<'_>,
    info: ImageInfo,
    deadline: Deadline,
) -> Result<Option<ImageInfo>, String> {
    let unpacked = info.chain_id.is_empty() || has_snapshot(session, &info.chain_id, deadline)?;
    Ok(unpacked.then_some(info))
}

fn get_image_on(
    session: &mut Session<'_>,
    name: &str,
    deadline: Deadline,
) -> Result<Option<ImageInfo>, String> {
    let response: GetImageResponse = match session.unary(
        PATH_IMAGES_GET,
        &GetImageRequest {
            name: name.to_owned(),
        },
        deadline,
    ) {
        Ok(resp) => resp,
        Err(status) if status.code() == Some(GrpcCode::NotFound) => return Ok(None),
        Err(status) => return Err(format_status(&format!("getting image `{name}`"), &status)),
    };
    let Some(image) = response.image else {
        return Ok(None);
    };
    image_info(session, image, deadline).map(Some)
}

fn image_info(
    session: &mut Session<'_>,
    image: proto::Image,
    deadline: Deadline,
) -> Result<ImageInfo, String> {
    let name = image.name;
    let target = image
        .target
        .ok_or_else(|| format!("containerd image `{name}` has no target descriptor"))?;
    if !MANIFEST_MEDIA_TYPES.contains(&target.media_type.as_str()) {
        return Err(format!(
            "`{name}` names an `{}`, not a single-platform image manifest: name an image built \
             for one platform with no attestation index",
            target.media_type
        ));
    }

    let manifest_bytes = read_content_blob(session, &target.digest, deadline)?;
    let manifest: ManifestJson = serde_json::from_slice(&manifest_bytes).map_err(|error| {
        format!(
            "parsing manifest `{}` of image `{name}` failed: {error}",
            target.digest
        )
    })?;
    let config_bytes = read_content_blob(session, &manifest.config.digest, deadline)?;
    let config: ImageConfigJson = serde_json::from_slice(&config_bytes).map_err(|error| {
        format!(
            "parsing config `{}` of image `{name}` failed: {error}",
            manifest.config.digest
        )
    })?;

    let size_bytes = total_image_size(target.size, &manifest, manifest_bytes.len());
    let chain = chain_id(&config.rootfs.diff_ids);
    let working_dir = parse_working_dir(config.config.working_dir.as_deref(), &name)?;
    Ok(ImageInfo {
        name,
        digest: target.digest,
        platform: Platform {
            os: config.os,
            architecture: config.architecture,
            variant: config.variant.filter(|v| !v.is_empty()),
        },
        chain_id: chain,
        env: config.config.env.unwrap_or_default(),
        working_dir,
        labels: config.config.labels.unwrap_or_default(),
        size_bytes,
    })
}

fn parse_working_dir(raw: Option<&str>, image: &str) -> Result<AbsolutePath, String> {
    let Some(raw) = raw.filter(|dir| !dir.is_empty()) else {
        return Ok(AbsolutePath::root());
    };
    if !raw.starts_with('/') {
        return Err(format!(
            "image `{image}` has non-absolute WorkingDir `{}`",
            raw.escape_debug()
        ));
    }
    // Collapse redundant `/` and `.` segments (e.g. `WORKDIR /app/`) before checking
    // `AbsolutePath`.
    let mut normalized = String::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        normalized.push('/');
        normalized.push_str(segment);
    }
    if normalized.is_empty() {
        return Ok(AbsolutePath::root());
    }
    AbsolutePath::try_from(normalized)
        .map_err(|why| format!("image `{image}` has invalid WorkingDir `{raw}`: {why}"))
}

fn total_image_size(target_size: i64, manifest: &ManifestJson, manifest_len: usize) -> u64 {
    let manifest_bytes = u64::try_from(target_size).unwrap_or(manifest_len as u64);
    let config_bytes = u64::try_from(manifest.config.size).unwrap_or(0);
    let layers_bytes: u64 = manifest
        .layers
        .iter()
        .map(|layer| u64::try_from(layer.size).unwrap_or(0))
        .fold(0_u64, u64::saturating_add);
    manifest_bytes
        .saturating_add(config_bytes)
        .saturating_add(layers_bytes)
}

pub fn find_image_by_digest(
    socket: &Path,
    namespace: &str,
    digest: &str,
    deadline: Deadline,
) -> Result<Option<ImageInfo>, String> {
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("finding image `{digest}`"), &status))?;
    let response: ListImagesResponse = session
        .unary(
            PATH_IMAGES_LIST,
            &ListImagesRequest {
                filters: vec![format!("target.digest=={digest}")],
            },
            deadline,
        )
        .map_err(|status| format_status(&format!("finding image `{digest}`"), &status))?;
    let Some(image) = response.images.into_iter().next() else {
        return Ok(None);
    };
    let info = image_info(&mut session, image, deadline)?;
    if_unpacked(&mut session, info, deadline)
}

pub fn list_images(socket: &Path, namespace: &str) -> Result<Vec<ListedImage>, String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status("listing images", &status))?;
    let response: ListImagesResponse = session
        .unary(
            PATH_IMAGES_LIST,
            &ListImagesRequest {
                filters: Vec::new(),
            },
            deadline,
        )
        .map_err(|status| format_status("listing images", &status))?;

    Ok(response
        .images
        .into_iter()
        .map(|image| {
            let (digest, media_type, size_bytes) = image.target.map_or_else(
                || (String::new(), String::new(), 0),
                |desc| {
                    (
                        desc.digest,
                        desc.media_type,
                        u64::try_from(desc.size).unwrap_or(0),
                    )
                },
            );
            ListedImage {
                name: image.name,
                digest,
                media_type,
                size_bytes,
                labels: image.labels,
            }
        })
        .collect())
}

pub fn delete_image(socket: &Path, namespace: &str, name: &str) -> Result<(), String> {
    let deadline = Deadline::after(CALL_TIMEOUT);
    let mut session = Session::connect(socket, namespace, deadline)
        .map_err(|status| format_status(&format!("deleting image `{name}`"), &status))?;
    let result: Result<Empty, _> = session.unary(
        PATH_IMAGES_DELETE,
        &DeleteImageRequest {
            name: name.to_owned(),
            sync: true,
            target: None,
        },
        deadline,
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(&format!("deleting image `{name}`"), &status)),
    }
}

fn read_content_blob(
    session: &mut Session<'_>,
    digest: &str,
    deadline: Deadline,
) -> Result<Vec<u8>, String> {
    let chunks: Vec<ReadContentResponse> = session
        .server_streaming(
            PATH_CONTENT_READ,
            &ReadContentRequest {
                digest: digest.to_owned(),
                offset: 0,
                size: 0,
            },
            deadline,
            MAX_JSON_BLOB_BYTES,
        )
        .map_err(|status| format_status(&format!("reading content `{digest}`"), &status))?;

    let mut data = Vec::new();
    for chunk in chunks {
        if data.len().saturating_add(chunk.data.len()) > MAX_JSON_BLOB_BYTES {
            return Err(format!(
                "content blob `{digest}` exceeds the {MAX_JSON_BLOB_BYTES}-byte metadata cap"
            ));
        }
        if data.is_empty() {
            data = chunk.data;
        } else {
            data.extend_from_slice(&chunk.data);
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::chain_id;

    #[test]
    fn chain_id_matches_oci_spec_vectors() {
        assert_eq!(chain_id::<&str>(&[]), "");

        let layer_a = "sha256:6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b";
        let layer_b = "sha256:d4735e3a265e16eee03f59718b9b5d03019c07d8b6c51f90da3a666eec13ab35";
        let layer_c = "sha256:4e07408562bedb8b60ce05c1decfe3ad16b72230967de01f640b7e4729b49fce";

        assert_eq!(chain_id(&[layer_a]), layer_a);

        // Reference: sha256(layer_a + " " + layer_b)
        let ab = chain_id(&[layer_a, layer_b]);
        assert_eq!(
            ab,
            "sha256:53e60bc18399d11a8953c224619cd6147f2f8ef1233acf2818575ba1a17f7ca2"
        );

        // Reference: sha256(ab + " " + layer_c)
        let abc = chain_id(&[layer_a, layer_b, layer_c]);
        assert_eq!(abc, chain_id(&[ab.as_str(), layer_c]));
        assert_eq!(
            abc,
            "sha256:2c39000a5bc99e4311f3dc333b5a0173692f6a77d9de0847a087ad7e09edf5f8"
        );
    }
}
