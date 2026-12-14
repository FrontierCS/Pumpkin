//! OCI manifest and image config verification (single-platform manifest + platform check).

use http_client::http::Uri;
use schema::ir::Image;
use stdx::Deadline;

use super::oci::{MAX_MANIFEST_BYTES, OPERATION_TIMEOUT, Registry, Scheme, read_bounded};
use super::{Host, ManifestRef, RegistryAddress, RepositoryName};
use crate::Platform;

const MAX_BLOB_REDIRECTS: usize = 5;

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
        let (config, auth) = self.fetch_manifest(repository, image, by)?;
        let bytes = self.fetch_blob(repository, config.digest(), auth.as_deref(), by)?;
        config.check(&bytes, platform, runs)
    }

    fn fetch_manifest<'a>(
        &'a self,
        repository: &'a RepositoryName,
        image: &'a Image,
        by: Deadline,
    ) -> Result<(oci::Config<'a>, Option<String>), String> {
        let qualified = ManifestRef::Digest(image).qualified(repository);
        let (response, auth_header) = self.get_manifest(repository, image, None, by)?;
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
        if let Some(header) = response.headers().get("docker-content-digest") {
            let found = self.parse_digest_header(header, &qualified)?;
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
        let body = read_bounded(response, MAX_MANIFEST_BYTES, &qualified, self.address())?;
        let config = oci::manifest(
            self.address().as_str(),
            repository.as_str(),
            image,
            header_type.as_deref(),
            &body,
        )?;
        Ok((config, auth_header))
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
            let resp = self.get_with_retry(&initial_url, accept, Some(auth), &target, by)?;
            if resp.status().as_u16() == 401 {
                self.oci_get(&initial_url, accept, None, by)?.0
            } else {
                resp
            }
        } else {
            self.oci_get(&initial_url, accept, None, by)?.0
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
                response = self.get_with_retry(&next_url, accept, None, &redirect_target, by)?;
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

fn resolve_redirect_url(
    current_url: &str,
    location: &str,
    allowed_scheme: Scheme,
    registry: &RegistryAddress,
) -> Result<String, String> {
    let current = Uri::try_from(current_url).map_err(|error| {
        format!("invalid URL `{current_url}` while following redirect: {error}")
    })?;
    let uri = http_client::redirect(&current, location).map_err(|error| {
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
        Some("https") => Ok(uri.to_string()),
        Some("http") if allowed_scheme == Scheme::Http && host.is_loopback() => Ok(uri.to_string()),
        _ => Err(format!(
            "registry `{registry}` returned a non-HTTPS blob redirect `{}`",
            location.escape_debug()
        )),
    }
}
