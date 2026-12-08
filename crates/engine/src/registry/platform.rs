//! OCI manifest and image config verification (single-platform manifest + platform check).

use std::io::Read as _;

use schema::ir::{Image, Sha256Digest};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;
use ureq::http::{Response, Uri};

use super::oci::{MAX_MANIFEST_BYTES, Method, OPERATION_TIMEOUT, Registry, Scheme};
use super::{Host, ManifestRef, RegistryAddress, RepositoryName};
use crate::{MANIFEST_TYPES, Platform};

const MAX_BLOB_REDIRECTS: usize = 5;
const INDEX_TYPES: [&str; 2] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

impl Registry {
    /// Verifies that `image` exists in `repository`, is a single-platform image manifest (not an
    /// index), and targets `platform`.
    pub fn check_manifest_platform(
        &self,
        repository: &RepositoryName,
        image: &Image,
        platform: &Platform,
        runs: &str,
    ) -> Result<(), String> {
        let by = Deadline::after(OPERATION_TIMEOUT);
        let qualified = ManifestRef::Digest(image).qualified(repository);
        let (config_digest, auth_header) = self.fetch_config_digest(repository, image, by)?;
        let config_bytes =
            self.fetch_blob(repository, &config_digest, auth_header.as_deref(), by)?;
        let actual_config_digest =
            Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&config_bytes)));
        if actual_config_digest.as_str() != config_digest.as_str() {
            return Err(format!(
                "config blob `{}/{repository}@{config_digest}` hashed to {}, not {config_digest}",
                self.address(),
                actual_config_digest.as_str()
            ));
        }
        let config: ImageConfig = serde_json::from_slice(&config_bytes).map_err(|error| {
            format!(
                "config blob `{config_digest}` of `{qualified}` in registry `{}` is not valid \
                 image config JSON: {error}",
                self.address()
            )
        })?;
        let actual = Platform::new(config.os, config.architecture);
        if actual != *platform {
            return Err(format!(
                "{image} is an image for {actual}, but {runs} {platform}: name an image for \
                 {platform}"
            ));
        }
        Ok(())
    }

    fn fetch_config_digest(
        &self,
        repository: &RepositoryName,
        image: &Image,
        by: Deadline,
    ) -> Result<(Image, Option<String>), String> {
        let url = format!(
            "{}://{}/v2/{repository}/manifests/{image}",
            self.scheme().as_str(),
            self.address()
        );
        let qualified = ManifestRef::Digest(image).qualified(repository);
        let accept = MANIFEST_TYPES
            .into_iter()
            .chain(INDEX_TYPES)
            .collect::<Vec<_>>()
            .join(", ");
        let (response, auth_header) = self.oci_request(Method::Get, &url, &accept, None, by)?;
        match response.status().as_u16() {
            200 => {}
            404 => {
                return Err(format!(
                    "`{}/{repository}@{image}` is not in the registry: build it with Pumpkin \
                     or push it to `{}/{repository}`",
                    self.address(),
                    self.address()
                ));
            }
            status @ (401 | 403) => {
                return Err(format!(
                    "registry `{}` refused access to `{qualified}` (HTTP {status}): \
                     check credentials and permissions",
                    self.address()
                ));
            }
            status => {
                return Err(format!(
                    "fetching `{qualified}` from registry `{}` returned unexpected HTTP {status}",
                    self.address()
                ));
            }
        }
        let config_digest = self.parse_single_manifest(response, repository, image, &qualified)?;
        Ok((config_digest, auth_header))
    }

    fn parse_single_manifest(
        &self,
        response: Response<ureq::Body>,
        repository: &RepositoryName,
        image: &Image,
        qualified: &str,
    ) -> Result<Image, String> {
        if let Some(header) = response.headers().get("docker-content-digest") {
            let found = self.parse_digest_header(header, qualified)?;
            if found != *image {
                return Err(format!(
                    "`{}/{repository}@{image}` resolved to {found}, not {image}",
                    self.address()
                ));
            }
        }
        let header_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_owned());
        let body = read_bounded(response, MAX_MANIFEST_BYTES, qualified, self.address())?;
        let actual_digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&body)));
        if actual_digest.as_str() != image.as_str() {
            return Err(format!(
                "`{}/{repository}@{image}` body hashed to {}, not {image}",
                self.address(),
                actual_digest.as_str()
            ));
        }
        if let Some(media_type) = header_type.as_deref()
            && !MANIFEST_TYPES.contains(&media_type)
        {
            return Err(not_single_manifest(image, media_type));
        }
        let manifest: OciManifest = serde_json::from_slice(&body).map_err(|error| {
            format!(
                "manifest `{qualified}` from registry `{}` is not valid JSON: {error}",
                self.address()
            )
        })?;
        if let Some(media_type) = manifest.media_type.as_deref()
            && !MANIFEST_TYPES.contains(&media_type)
        {
            return Err(not_single_manifest(image, media_type));
        }
        if manifest.manifests.is_some() {
            return Err(not_single_manifest(
                image,
                "application/vnd.oci.image.index.v1+json",
            ));
        }
        let config_digest_raw = manifest.config.map(|c| c.digest).ok_or_else(|| {
            format!(
                "manifest `{qualified}` from registry `{}` has no `config.digest`",
                self.address()
            )
        })?;
        Image::try_from(config_digest_raw.clone()).map_err(|error| {
            format!(
                "manifest `{qualified}` from registry `{}` has invalid config digest \
                 `{config_digest_raw}`: {error}",
                self.address()
            )
        })
    }

    fn fetch_blob(
        &self,
        repository: &RepositoryName,
        digest: &Image,
        auth_header: Option<&str>,
        by: Deadline,
    ) -> Result<Vec<u8>, String> {
        let initial_url = format!(
            "{}://{}/v2/{repository}/blobs/{digest}",
            self.scheme().as_str(),
            self.address()
        );
        let qualified = format!("{repository}@{digest}");
        let accept = "application/octet-stream, application/json, */*";
        let target = format!("registry `{}`", self.address());
        let mut response = if let Some(auth) = auth_header {
            let resp =
                self.send_with_retry(Method::Get, &initial_url, accept, Some(auth), &target, by)?;
            if resp.status().as_u16() == 401 {
                self.oci_request(Method::Get, &initial_url, accept, None, by)?
                    .0
            } else {
                resp
            }
        } else {
            self.oci_request(Method::Get, &initial_url, accept, None, by)?
                .0
        };
        let mut current_url = initial_url;
        for _ in 0..MAX_BLOB_REDIRECTS {
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        format!(
                            "registry `{}` redirected blob `{qualified}` (HTTP {status}) without \
                             a `Location` header",
                            self.address()
                        )
                    })?;
                let next_url =
                    resolve_redirect_url(&current_url, location, self.scheme(), self.address())?;
                let redirect_target = format!("blob redirect for `{qualified}`");
                // Never forward registry Authorization headers to redirected blob storage.
                response = self.send_with_retry(
                    Method::Get,
                    &next_url,
                    accept,
                    None,
                    &redirect_target,
                    by,
                )?;
                current_url = next_url;
                continue;
            }
            return match status {
                200 => read_bounded(response, MAX_MANIFEST_BYTES, &qualified, self.address()),
                401 | 403 => Err(format!(
                    "registry `{}` refused access to blob `{qualified}` (HTTP {status}): \
                     check credentials and permissions",
                    self.address()
                )),
                _ => Err(format!(
                    "fetching blob `{qualified}` from registry `{}` returned unexpected HTTP \
                     {status}",
                    self.address()
                )),
            };
        }
        Err(format!(
            "fetching blob `{qualified}` from registry `{}` exceeded {MAX_BLOB_REDIRECTS} redirects",
            self.address()
        ))
    }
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

fn read_bounded(
    response: Response<ureq::Body>,
    limit: u64,
    qualified: &str,
    registry: &RegistryAddress,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut body)
        .map_err(|error| {
            format!("reading `{qualified}` from registry `{registry}` failed: {error}")
        })?;
    if body.len() as u64 > limit {
        return Err(format!(
            "`{qualified}` from registry `{registry}` exceeded {limit} bytes"
        ));
    }
    Ok(body)
}

fn resolve_redirect_url(
    current_url: &str,
    location: &str,
    allowed_scheme: Scheme,
    registry: &RegistryAddress,
) -> Result<String, String> {
    let resolved = if location.starts_with('/') {
        let current = Uri::try_from(current_url).map_err(|error| {
            format!("invalid URL `{current_url}` while following redirect: {error}")
        })?;
        let scheme = current.scheme_str().unwrap_or(allowed_scheme.as_str());
        let authority = current
            .authority()
            .map_or(registry.as_str(), ureq::http::uri::Authority::as_str);
        format!("{scheme}://{authority}{location}")
    } else {
        location.to_owned()
    };
    let uri = Uri::try_from(resolved.as_str()).map_err(|error| {
        format!(
            "registry `{registry}` returned invalid redirect `{}`: {error}",
            location.escape_debug()
        )
    })?;
    let Some(authority) = uri.authority() else {
        return Err(format!(
            "registry `{registry}` returned redirect without a host: `{}`",
            location.escape_debug()
        ));
    };
    let host = Host::parse_uri_host(authority.host()).ok_or_else(|| {
        format!(
            "registry `{registry}` returned redirect with invalid host: `{}`",
            location.escape_debug()
        )
    })?;
    match uri.scheme_str() {
        Some("https") => Ok(resolved),
        Some("http") if allowed_scheme == Scheme::Http && host.is_loopback() => Ok(resolved),
        _ => Err(format!(
            "registry `{registry}` returned a non-HTTPS blob redirect `{}`",
            location.escape_debug()
        )),
    }
}
