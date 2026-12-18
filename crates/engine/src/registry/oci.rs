//! OCI Distribution Spec client for repository checks and manifest digest lookups.

use std::fmt::Write as _;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::Duration;
use std::{env, fs, thread};

use http_client::http::{HeaderValue, Request, Response, Uri};
use http_client::live::{self, Body};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use schema::ir::{Image, Sha256Digest};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;
use tls::Client;

use super::{
    CredentialHelper, Credentials, Host, Login, ManifestRef, RegistryAddress, RegistryConfig,
    RepositoryName, helper,
};
use crate::MANIFEST_TYPES;

pub(super) const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: usize = 4;
const MAX_ERROR_BODY: u64 = 64 * 1024;
// OCI Distribution Spec (v1.1.1) recommends supporting manifests of at least 4 MB:
// https://github.com/opencontainers/distribution-spec/blob/a139cc423184af6078077b9b7ee336eddbd03f8f/spec.md#L493-L495
pub(super) const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const PROBE_DIGEST: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000000";

// Include OCI image indexes and Docker manifest lists alongside single-platform manifests so
// registries like GHCR and GCR do not return false-negative 404s when a reference holds an index.
const _: () = assert!(
    MANIFEST_TYPES.len() == 2,
    "`ACCEPT_MANIFESTS` takes each of `MANIFEST_TYPES` by its index"
);
const ACCEPT_MANIFESTS: [&str; 4] = [
    MANIFEST_TYPES[0],
    MANIFEST_TYPES[1],
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

const SYSTEM_CA_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scheme {
    Https,
    Http,
}

impl Scheme {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Http => "http",
        }
    }
}

/// An OCI registry client.
#[derive(Clone, Debug)]
pub struct Registry {
    config: RegistryConfig,
    client: Client,
    scheme: Scheme,
}

impl Registry {
    /// Creates an HTTPS registry client using `SSL_CERT_FILE` or the host's root certificates.
    pub fn try_new(config: RegistryConfig) -> Result<Self, String> {
        Ok(Self {
            config,
            client: system_roots()?,
            scheme: Scheme::Https,
        })
    }

    /// Creates an HTTPS registry client trusting only `root_der`.
    pub fn trusting_root(config: RegistryConfig, root_der: &[u8]) -> io::Result<Self> {
        Ok(Self {
            config,
            client: Client::trusting_der([root_der.to_vec()])?,
            scheme: Scheme::Https,
        })
    }

    /// Creates a plain-HTTP registry client, allowed only for loopback addresses.
    pub fn loopback_http(config: RegistryConfig) -> Result<Self, String> {
        if !config.address.is_loopback() {
            return Err(format!(
                "plain HTTP is allowed only for loopback registries, not `{}`",
                config.address
            ));
        }
        Ok(Self {
            config,
            client: Client::web_pki(),
            scheme: Scheme::Http,
        })
    }

    pub fn address(&self) -> &RegistryAddress {
        &self.config.address
    }

    pub fn credential_helper(&self) -> Option<&CredentialHelper> {
        self.config.credential_helper.as_ref()
    }

    pub fn cache(&self) -> Option<&RepositoryName> {
        self.config.cache.as_ref()
    }

    pub(crate) fn is_plain_http(&self) -> bool {
        self.scheme == Scheme::Http
    }

    pub(super) fn scheme(&self) -> Scheme {
        self.scheme
    }

    pub fn reference(&self, repository: &RepositoryName, image: &Image) -> String {
        format!("{}/{repository}@{image}", self.config.address)
    }

    /// Obtains fresh credentials from the configured credential helper, if any.
    pub fn login(&self) -> Result<Option<Login>, String> {
        self.config
            .credential_helper
            .as_ref()
            .map(|h| helper::get(h, &self.config.address))
            .transpose()
    }

    /// Verifies that the registry and `repository` are reachable with the configured credentials.
    pub fn check_repository(&self, repository: &RepositoryName) -> Result<(), String> {
        // Verify the credential helper up front before any long build, even if the repository
        // allows anonymous reads.
        let initial_login = self.login()?;
        let (response, _) = self.get_manifest(
            repository,
            PROBE_DIGEST,
            initial_login.as_ref(),
            Deadline::after(OPERATION_TIMEOUT),
        )?;
        let status = response.status().as_u16();
        match status {
            200 => Ok(()),
            404 => match classify_not_found(response, &self.config.address)? {
                NotFound::ManifestMissing => Ok(()),
                NotFound::RepositoryMissing => Err(format!(
                    "repository `{repository}` does not exist in registry `{}`",
                    self.config.address
                )),
                NotFound::Unrecognized => Err(format!(
                    "registry `{}` returned HTTP 404 for `{repository}` without an OCI \
                     `MANIFEST_UNKNOWN` response: check the registry address and repository name",
                    self.config.address
                )),
            },
            401 | 403 => Err(format!(
                "registry `{}` refused access to repository `{repository}` (HTTP {status}): \
                 check credentials and permissions",
                self.config.address
            )),
            _ => Err(format!(
                "checking repository `{repository}` in registry `{}` returned unexpected HTTP \
                 {status}",
                self.config.address
            )),
        }
    }

    /// Returns the manifest digest for `reference` in `repository`, or `None` if absent.
    ///
    /// Uses `GET` rather than `HEAD` so registries with pull-based lifecycle policies record the
    /// lookup as a pull, and hashes the manifest body when `Docker-Content-Digest` is omitted.
    pub fn manifest_digest(
        &self,
        repository: &RepositoryName,
        reference: ManifestRef<'_>,
    ) -> Result<Option<Image>, String> {
        let qualified = reference.qualified(repository);
        let (response, _) = self.get_manifest(
            repository,
            reference,
            None,
            Deadline::after(OPERATION_TIMEOUT),
        )?;
        let status = response.status().as_u16();
        match status {
            200 => {
                if let Some(header) = response.headers().get("docker-content-digest") {
                    return self.parse_digest_header(header, &qualified).map(Some);
                }
                let body = read_bounded(
                    response,
                    MAX_MANIFEST_BYTES,
                    &qualified,
                    &self.config.address,
                )?;
                if body.is_empty() {
                    return Err(format!(
                        "registry `{}` returned an empty manifest body for `{qualified}` without \
                         a `Docker-Content-Digest` header",
                        self.config.address
                    ));
                }
                let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&body)));
                let image = Image::try_from(digest.as_str().to_owned()).map_err(|error| {
                    format!(
                        "computing digest for `{qualified}` in registry `{}` failed: {error}",
                        self.config.address
                    )
                })?;
                Ok(Some(image))
            }
            404 => Ok(None),
            401 | 403 => Err(format!(
                "registry `{}` refused access to `{qualified}` (HTTP {status}): \
                 check credentials and permissions",
                self.config.address
            )),
            _ => Err(format!(
                "fetching `{qualified}` from registry `{}` returned unexpected HTTP {status}",
                self.config.address
            )),
        }
    }

    pub(super) fn parse_digest_header(
        &self,
        value: &HeaderValue,
        qualified: &str,
    ) -> Result<Image, String> {
        let digest = value.to_str().map_err(|_| {
            format!(
                "registry `{}` returned a non-UTF-8 `Docker-Content-Digest` header for \
                 `{qualified}`",
                self.config.address
            )
        })?;
        Image::try_from(digest.to_owned()).map_err(|error| {
            format!(
                "registry `{}` returned invalid digest `{digest}` for `{qualified}`: {error}",
                self.config.address
            )
        })
    }

    pub(super) fn get_manifest(
        &self,
        repository: &RepositoryName,
        reference: impl std::fmt::Display,
        prefetched_login: Option<&Login>,
        by: Deadline,
    ) -> Result<(Response<Body>, Option<String>), String> {
        let url = format!(
            "{}://{}/v2/{repository}/manifests/{reference}",
            self.scheme.as_str(),
            self.config.address
        );
        let accept = ACCEPT_MANIFESTS.join(", ");
        self.oci_get(&url, &accept, prefetched_login, by)
    }

    pub(super) fn oci_get(
        &self,
        url: &str,
        accept: &str,
        prefetched_login: Option<&Login>,
        by: Deadline,
    ) -> Result<(Response<Body>, Option<String>), String> {
        let target = format!("registry `{}`", self.config.address);
        let response = self.get_with_retry(url, accept, None, &target, by)?;
        if response.status().as_u16() != 401 {
            return Ok((response, None));
        }
        let headers: Vec<&str> = response
            .headers()
            .get_all("www-authenticate")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if headers.is_empty() {
            return Err(format!(
                "registry `{}` returned HTTP 401 without a `WWW-Authenticate` header",
                self.config.address
            ));
        }
        let challenge = Challenge::pick(&headers, self.scheme, &self.config.address)?;
        let fetched;
        let login = if let Some(login) = prefetched_login {
            Some(login)
        } else {
            fetched = self.login()?;
            fetched.as_ref()
        };
        let auth_header = match challenge {
            Challenge::Basic => {
                let Some(login) = login else {
                    return Err(format!(
                        "registry `{}` requires authentication, but no `credential_helper` is \
                         configured",
                        self.config.address
                    ));
                };
                match login.credentials() {
                    Credentials::Basic { username, password } => {
                        Credentials::basic_header(username, password)
                    }
                    Credentials::IdentityToken(_) => {
                        return Err(format!(
                            "registry `{}` requested Basic authentication, but the credential \
                             helper returned an identity token instead of a username and password",
                            self.config.address
                        ));
                    }
                }
            }
            Challenge::Bearer {
                realm,
                service,
                scope,
            } => {
                self.fetch_bearer_token(&realm, service.as_deref(), scope.as_deref(), login, by)?
            }
        };
        let response = self.get_with_retry(url, accept, Some(&auth_header), &target, by)?;
        Ok((response, Some(auth_header)))
    }

    fn fetch_bearer_token(
        &self,
        realm: &BearerRealm,
        service: Option<&str>,
        scope: Option<&str>,
        login: Option<&Login>,
        by: Deadline,
    ) -> Result<String, String> {
        let target = format!("token endpoint `{}`", realm.as_str());
        let response = match login.map(Login::credentials) {
            Some(Credentials::IdentityToken(refresh_token)) => {
                let body = oauth2_refresh_body(refresh_token, service, scope);
                self.send_with_retry(
                    Method::PostForm { body: &body },
                    realm.as_str(),
                    "application/json",
                    &target,
                    by,
                )?
            }
            other => {
                let token_url = realm.token_url(service, scope);
                let auth = match other {
                    Some(Credentials::Basic { username, password }) => {
                        Some(Credentials::basic_header(username, password))
                    }
                    _ => None,
                };
                self.get_with_retry(&token_url, "application/json", auth.as_deref(), &target, by)?
            }
        };
        let status = response.status().as_u16();
        match status {
            200 => parse_token_response(response, realm.as_str()),
            401 | 403 => Err(format!(
                "registry `{}` token endpoint `{}` returned HTTP {status}: check credentials and \
                 permissions",
                self.config.address,
                realm.as_str()
            )),
            _ => Err(format!(
                "registry `{}` token endpoint `{}` returned HTTP {status}",
                self.config.address,
                realm.as_str()
            )),
        }
    }

    pub(super) fn get_with_retry(
        &self,
        url: &str,
        accept: &str,
        authorization: Option<&str>,
        target: &str,
        by: Deadline,
    ) -> Result<Response<Body>, String> {
        self.send_with_retry(Method::Get { authorization }, url, accept, target, by)
    }

    fn send_with_retry(
        &self,
        method: Method<'_>,
        url: &str,
        accept: &str,
        target: &str,
        by: Deadline,
    ) -> Result<Response<Body>, String> {
        let mut backoff = Duration::from_millis(200);
        for attempt in 1..=MAX_ATTEMPTS {
            let Some(remaining) = by.remaining() else {
                return Err(format!(
                    "contacting {target} timed out after {OPERATION_TIMEOUT:?}"
                ));
            };
            let result = self.send_once(method, url, accept, remaining);
            match result {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let transient = status == 429 || (500..=599).contains(&status);
                    if !transient || attempt == MAX_ATTEMPTS {
                        return Ok(response);
                    }
                }
                Err(error) => {
                    if !is_transient(&error) || attempt == MAX_ATTEMPTS {
                        return Err(format!("contacting {target} failed: {error}"));
                    }
                }
            }
            let Some(left) = by.remaining() else {
                return Err(format!(
                    "contacting {target} timed out after {OPERATION_TIMEOUT:?}"
                ));
            };
            thread::sleep(backoff.min(left));
            backoff *= 2;
        }
        unreachable!("retry loop returns on MAX_ATTEMPTS")
    }

    fn send_once(
        &self,
        method: Method<'_>,
        url: &str,
        accept: &str,
        timeout: Duration,
    ) -> io::Result<Response<Body>> {
        let request = match method {
            Method::Get { authorization } => {
                let mut get = Request::get(url).header("accept", accept);
                if let Some(auth) = authorization {
                    get = get.header("authorization", auth);
                }
                get.body(Vec::new())
            }
            Method::PostForm { body } => Request::post(url)
                .header("accept", accept)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(body.as_bytes().to_vec()),
        }
        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
        let uri = request.uri();
        let local = self.scheme == Scheme::Http
            && uri.scheme_str() == Some("http")
            && uri
                .host()
                .and_then(Host::parse_uri_host)
                .is_some_and(|host| host.is_loopback());
        if !local && uri.scheme_str() != Some("https") {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "registry requests require HTTPS",
            ));
        }
        live::send(request, &self.client, timeout, timeout)
    }
}

#[derive(Clone, Copy)]
enum Method<'a> {
    Get { authorization: Option<&'a str> },
    PostForm { body: &'a str },
}

pub(super) fn read_bounded(
    response: Response<Body>,
    limit: u64,
    qualified: &str,
    registry: &RegistryAddress,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    response
        .into_body()
        .copy_to(&mut body, limit + 1)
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

fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::TimedOut
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
            | ErrorKind::BrokenPipe
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::AddrNotAvailable
            | ErrorKind::NotFound
    )
}

#[derive(Debug, PartialEq, Eq)]
struct BearerRealm {
    url: String,
    has_query: bool,
}

impl BearerRealm {
    fn parse(
        realm: &str,
        allowed_scheme: Scheme,
        registry: &RegistryAddress,
    ) -> Result<Self, String> {
        let uri = Uri::try_from(realm).map_err(|error| {
            format!(
                "registry `{registry}` returned an invalid auth realm `{}`: {error}",
                realm.escape_debug()
            )
        })?;
        let Some(authority) = uri.authority() else {
            return Err(format!(
                "registry `{registry}` returned an auth realm without a host: `{}`",
                realm.escape_debug()
            ));
        };
        if authority.as_str().contains('@') {
            return Err(format!(
                "registry `{registry}` returned an auth realm with userinfo: `{}`",
                realm.escape_debug()
            ));
        }
        let host = Host::parse_uri_host(authority.host()).ok_or_else(|| {
            format!(
                "registry `{registry}` returned an auth realm with an invalid host: `{}`",
                realm.escape_debug()
            )
        })?;
        match uri.scheme_str() {
            Some("https") => {}
            Some("http") if allowed_scheme == Scheme::Http && host.is_loopback() => {}
            _ => {
                return Err(format!(
                    "registry `{registry}` returned a non-HTTPS auth realm `{}`",
                    realm.escape_debug()
                ));
            }
        }
        Ok(Self {
            url: realm.to_owned(),
            has_query: uri.query().is_some(),
        })
    }

    fn as_str(&self) -> &str {
        &self.url
    }

    fn token_url(&self, service: Option<&str>, scope: Option<&str>) -> String {
        let mut token_url = self.url.clone();
        let mut sep = if self.has_query { '&' } else { '?' };
        for (key, value) in [("service", service), ("scope", scope)] {
            if let Some(value) = value {
                token_url.push(sep);
                token_url.push_str(key);
                token_url.push('=');
                percent_encode(value, &mut token_url);
                sep = '&';
            }
        }
        token_url
    }
}

fn oauth2_refresh_body(refresh_token: &str, service: Option<&str>, scope: Option<&str>) -> String {
    let mut body = String::from("grant_type=refresh_token&client_id=pumpkin");
    for (key, value) in [
        ("service", service),
        ("scope", scope),
        ("refresh_token", Some(refresh_token)),
    ] {
        if let Some(value) = value {
            body.push('&');
            body.push_str(key);
            body.push('=');
            percent_encode(value, &mut body);
        }
    }
    body
}

#[derive(Debug, PartialEq, Eq)]
enum Challenge {
    Basic,
    Bearer {
        realm: BearerRealm,
        service: Option<String>,
        scope: Option<String>,
    },
}

impl Challenge {
    // Prefer Bearer when a registry advertises both.
    fn pick(headers: &[&str], scheme: Scheme, registry: &RegistryAddress) -> Result<Self, String> {
        let mut basic = false;
        for header in headers {
            for challenge in split_challenges(header) {
                if let Some(parsed) = Self::parse_one(&challenge, scheme, registry)? {
                    match parsed {
                        bearer @ Self::Bearer { .. } => return Ok(bearer),
                        Self::Basic => basic = true,
                    }
                }
            }
        }
        if basic {
            return Ok(Self::Basic);
        }
        Err(format!(
            "registry `{registry}` returned an unsupported `WWW-Authenticate` challenge: `{}`",
            headers.join(", ").escape_debug()
        ))
    }

    fn parse_one(
        challenge: &str,
        scheme: Scheme,
        registry: &RegistryAddress,
    ) -> Result<Option<Self>, String> {
        let trimmed = challenge.trim();
        let (auth_scheme, rest) = match trimmed.split_once(|c: char| c.is_ascii_whitespace()) {
            Some((s, r)) => (s, r.trim()),
            None => (trimmed, ""),
        };
        if auth_scheme.eq_ignore_ascii_case("basic") {
            return Ok(Some(Self::Basic));
        }
        if !auth_scheme.eq_ignore_ascii_case("bearer") {
            return Ok(None);
        }
        let Some(params) = parse_auth_params(rest) else {
            return Ok(None);
        };
        let Some((_, raw_realm)) = params.iter().find(|(k, _)| k.eq_ignore_ascii_case("realm"))
        else {
            return Ok(None);
        };
        let realm = BearerRealm::parse(raw_realm, scheme, registry)?;
        let service = params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("service"))
            .map(|(_, v)| v.clone());
        let scope = params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("scope"))
            .map(|(_, v)| v.clone());
        Ok(Some(Self::Bearer {
            realm,
            service,
            scope,
        }))
    }
}

fn split_challenges(header: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    let bytes = header.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            continue;
        }
        if b == b'"' {
            in_quotes = true;
        } else if b == b',' {
            // A comma starts a new challenge when the next token is not a `key=value` parameter
            // (allowing RFC 9110 bad whitespace before `=`).
            let after = header[i + 1..].trim_start();
            let next_word_end = after
                .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == ',')
                .unwrap_or(after.len());
            let after_word = after[next_word_end..].trim_start_matches([' ', '\t']);
            let starts_new = next_word_end == 0 || !after_word.starts_with('=');
            if starts_new {
                parts.push(header[start..i].trim().to_owned());
                start = i + 1;
            }
        }
    }
    let tail = header[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_owned());
    }
    parts
}

fn parse_auth_params(mut rest: &str) -> Option<Vec<(String, String)>> {
    let mut params = Vec::new();
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_ascii_whitespace());
        if rest.is_empty() {
            break;
        }
        let eq = rest.find('=')?;
        let key = rest[..eq].trim().to_owned();
        if key.is_empty() {
            return None;
        }
        rest = rest[eq + 1..].trim_start();
        let value = if let Some(after_quote) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = after_quote.char_indices();
            let mut closed = None;
            while let Some((idx, ch)) = chars.next() {
                match ch {
                    '\\' => {
                        let (_, escaped) = chars.next()?;
                        out.push(escaped);
                    }
                    '"' => {
                        closed = Some(idx);
                        break;
                    }
                    other => out.push(other),
                }
            }
            let end = closed?;
            rest = &after_quote[end + 1..];
            out
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            let val = rest[..end].trim().to_owned();
            rest = &rest[end..];
            val
        };
        params.push((key, value));
    }
    Some(params)
}

fn percent_encode(input: &str, out: &mut String) {
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

fn parse_token_response(response: Response<Body>, realm: &str) -> Result<String, String> {
    let mut body = Vec::new();
    response
        .into_body()
        .copy_to(&mut body, MAX_ERROR_BODY)
        .map_err(|error| format!("reading token response from `{realm}` failed: {error}"))?;
    let parsed: TokenResponse = serde_json::from_slice(&body)
        .map_err(|error| format!("token endpoint `{realm}` did not return valid JSON: {error}"))?;
    let token = parsed
        .token
        .or(parsed.access_token)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            format!("token endpoint `{realm}` returned neither `token` nor `access_token`")
        })?;
    Ok(format!("Bearer {token}"))
}

#[derive(Deserialize)]
struct ErrorBody {
    errors: Vec<OciError>,
}

#[derive(Deserialize)]
struct OciError {
    code: OciErrorCode,
}

// OCI Distribution Spec (v1.1.1) error codes:
// https://github.com/opencontainers/distribution-spec/blob/a139cc423184af6078077b9b7ee336eddbd03f8f/spec.md#L786-L824
#[derive(Deserialize, PartialEq, Eq)]
enum OciErrorCode {
    #[serde(rename = "NAME_UNKNOWN")]
    NameUnknown,
    #[serde(rename = "MANIFEST_UNKNOWN")]
    ManifestUnknown,
    #[serde(other)]
    Other,
}

enum NotFound {
    RepositoryMissing,
    ManifestMissing,
    Unrecognized,
}

fn classify_not_found(
    response: Response<Body>,
    registry: &RegistryAddress,
) -> Result<NotFound, String> {
    let has_oci_header = response
        .headers()
        .get("docker-distribution-api-version")
        .is_some();
    let mut body = Vec::new();
    response
        .into_body()
        .copy_to(&mut body, MAX_ERROR_BODY)
        .map_err(|error| {
            format!("reading 404 response from registry `{registry}` failed: {error}")
        })?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(if has_oci_header {
            NotFound::ManifestMissing
        } else {
            NotFound::Unrecognized
        });
    }
    let Ok(parsed) = serde_json::from_slice::<ErrorBody>(&body) else {
        return Ok(NotFound::Unrecognized);
    };
    if parsed
        .errors
        .iter()
        .any(|e| e.code == OciErrorCode::NameUnknown)
    {
        Ok(NotFound::RepositoryMissing)
    } else if parsed
        .errors
        .iter()
        .any(|e| e.code == OciErrorCode::ManifestUnknown)
        || (has_oci_header && parsed.errors.is_empty())
    {
        Ok(NotFound::ManifestMissing)
    } else {
        Ok(NotFound::Unrecognized)
    }
}

fn parse_pem_bundle(bytes: &[u8]) -> Vec<Vec<u8>> {
    CertificateDer::pem_slice_iter(bytes)
        .filter_map(Result::ok)
        .map(|der| der.to_vec())
        .collect()
}

fn system_roots() -> Result<Client, String> {
    if let Some(explicit) = env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(explicit);
        let bytes = fs::read(&path).map_err(|error| {
            format!("SSL_CERT_FILE ({}) cannot be read: {error}", path.display())
        })?;
        let certs = parse_pem_bundle(&bytes);
        if certs.is_empty() {
            return Err(format!(
                "SSL_CERT_FILE ({}) contains no PEM certificates",
                path.display()
            ));
        }
        return Client::trusting_der(certs).map_err(|error| error.to_string());
    }
    for path in SYSTEM_CA_BUNDLES {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let certs = parse_pem_bundle(&bytes);
        if !certs.is_empty() {
            return Client::trusting_der(certs).map_err(|error| error.to_string());
        }
    }
    Ok(Client::web_pki())
}
