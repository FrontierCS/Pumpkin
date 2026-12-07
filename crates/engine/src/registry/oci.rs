//! OCI Distribution Spec client for repository checks and manifest digest lookups.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;
use std::{env, fs, thread};

use schema::ir::{Image, Sha256Digest};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;
use ureq::http::{HeaderValue, Response, Uri};
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig};

use super::{
    CredentialHelper, Credentials, Host, Login, ManifestRef, RegistryAddress, RegistryConfig,
    RepositoryName, helper,
};
use crate::MANIFEST_TYPES;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: usize = 4;
const MAX_ERROR_BODY: u64 = 64 * 1024;
// OCI Distribution Spec recommends registries support manifests up to at least 4 MiB.
pub(super) const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const PROBE_DIGEST: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000000";

// Include OCI image indexes and Docker manifest lists alongside single-platform manifests so
// registries like GHCR and GCR do not return false-negative 404s when a reference holds an index.
const _: () = assert!(MANIFEST_TYPES.len() == 2);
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
    agent: ureq::Agent,
    scheme: Scheme,
}

impl Registry {
    /// Creates an HTTPS registry client using `SSL_CERT_FILE` or the host's root certificates.
    pub fn new(config: RegistryConfig) -> Result<Self, String> {
        Ok(Self::with_roots(config, system_roots()?, Scheme::Https))
    }

    /// Creates an HTTPS registry client trusting only `root_der`.
    pub fn trusting_root(config: RegistryConfig, root_der: &[u8]) -> Self {
        let cert = Certificate::from_der(root_der).to_owned();
        Self::with_roots(config, RootCerts::new_with_certs(&[cert]), Scheme::Https)
    }

    /// Creates a plain-HTTP registry client, allowed only for loopback addresses.
    pub fn loopback_http(config: RegistryConfig) -> Result<Self, String> {
        if !config.address.is_loopback() {
            return Err(format!(
                "plain HTTP is allowed only for loopback registries, not `{}`",
                config.address
            ));
        }
        Ok(Self::with_roots(config, RootCerts::WebPki, Scheme::Http))
    }

    fn with_roots(config: RegistryConfig, roots: RootCerts, scheme: Scheme) -> Self {
        let agent = ureq::Agent::config_builder()
            .tls_config(TlsConfig::builder().root_certs(roots).build())
            .https_only(scheme == Scheme::Https)
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build()
            .into();
        Self {
            config,
            agent,
            scheme,
        }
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
        let url = format!(
            "{}://{}/v2/{repository}/manifests/{PROBE_DIGEST}",
            self.scheme.as_str(),
            self.config.address
        );
        let by = Deadline::after(OPERATION_TIMEOUT);
        let (response, _) = self.manifest_request(Method::Get, &url, initial_login.as_ref(), by)?;
        let status = response.status().as_u16();
        let has_oci_header = response
            .headers()
            .get("docker-distribution-api-version")
            .is_some();
        match status {
            200 => Ok(()),
            404 => match read_not_found_body(response, &self.config.address)? {
                NotFoundBody::OciErrors(codes) => {
                    if codes.iter().any(|code| code == "NAME_UNKNOWN") {
                        return Err(format!(
                            "repository `{repository}` does not exist in registry `{}`",
                            self.config.address
                        ));
                    }
                    if codes.iter().any(|code| code == "MANIFEST_UNKNOWN")
                        || (has_oci_header && codes.is_empty())
                    {
                        return Ok(());
                    }
                    Err(format!(
                        "registry `{}` returned HTTP 404 for `{repository}` without an OCI \
                         `MANIFEST_UNKNOWN` response: check the registry address and repository \
                         name",
                        self.config.address
                    ))
                }
                NotFoundBody::Empty if has_oci_header => Ok(()),
                NotFoundBody::Empty | NotFoundBody::Other => Err(format!(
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
    pub fn manifest_digest(
        &self,
        repository: &RepositoryName,
        reference: ManifestRef<'_>,
    ) -> Result<Option<Image>, String> {
        let url = format!(
            "{}://{}/v2/{repository}/manifests/{reference}",
            self.scheme.as_str(),
            self.config.address
        );
        let qualified = reference.qualified(repository);
        let by = Deadline::after(OPERATION_TIMEOUT);
        let (response, auth_header) = self.manifest_request(Method::Head, &url, None, by)?;
        let status = response.status().as_u16();
        match status {
            200 => {
                if let Some(header) = response.headers().get("docker-content-digest") {
                    return self.parse_digest_header(header, &qualified).map(Some);
                }
                // Per OCI Distribution Spec, `Docker-Content-Digest` is `SHOULD` on `HEAD`; fall
                // back to `GET` and hash the manifest body when omitted.
                self.manifest_digest_via_get(&url, &qualified, auth_header.as_deref(), by)
            }
            404 => Ok(None),
            401 | 403 => Err(format!(
                "registry `{}` refused access to `{qualified}` (HTTP {status}): \
                 check credentials and permissions",
                self.config.address
            )),
            _ => Err(format!(
                "checking `{qualified}` in registry `{}` returned unexpected HTTP {status}",
                self.config.address
            )),
        }
    }

    fn manifest_digest_via_get(
        &self,
        url: &str,
        qualified: &str,
        auth_header: Option<&str>,
        by: Deadline,
    ) -> Result<Option<Image>, String> {
        let response = if let Some(auth) = auth_header {
            let accept = ACCEPT_MANIFESTS.join(", ");
            let target = format!("registry `{}`", self.config.address);
            self.send_with_retry(Method::Get, url, &accept, Some(auth), &target, by)?
        } else {
            self.manifest_request(Method::Get, url, None, by)?.0
        };
        let status = response.status().as_u16();
        match status {
            200 => {
                if let Some(header) = response.headers().get("docker-content-digest") {
                    return self.parse_digest_header(header, qualified).map(Some);
                }
                let mut body = Vec::new();
                response
                    .into_body()
                    .into_reader()
                    .take(MAX_MANIFEST_BYTES + 1)
                    .read_to_end(&mut body)
                    .map_err(|error| {
                        format!(
                            "reading manifest `{qualified}` from registry `{}` failed: {error}",
                            self.config.address
                        )
                    })?;
                if body.len() as u64 > MAX_MANIFEST_BYTES {
                    return Err(format!(
                        "manifest `{qualified}` from registry `{}` exceeded {MAX_MANIFEST_BYTES} \
                         bytes",
                        self.config.address
                    ));
                }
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

    fn manifest_request(
        &self,
        method: Method<'_>,
        url: &str,
        prefetched_login: Option<&Login>,
        by: Deadline,
    ) -> Result<(Response<ureq::Body>, Option<String>), String> {
        let accept = ACCEPT_MANIFESTS.join(", ");
        self.oci_request(method, url, &accept, prefetched_login, by)
    }

    pub(super) fn oci_request(
        &self,
        method: Method<'_>,
        url: &str,
        accept: &str,
        prefetched_login: Option<&Login>,
        by: Deadline,
    ) -> Result<(Response<ureq::Body>, Option<String>), String> {
        let target = format!("registry `{}`", self.config.address);
        let response = self.send_with_retry(method, url, accept, None, &target, by)?;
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
        let response =
            self.send_with_retry(method, url, accept, Some(&auth_header), &target, by)?;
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
                    Method::PostForm(&body),
                    realm.as_str(),
                    "application/json",
                    None,
                    &target,
                    by,
                )?
            }
            Some(Credentials::Basic { username, password }) => {
                let token_url = realm.token_url(service, scope);
                let basic = Credentials::basic_header(username, password);
                self.send_with_retry(
                    Method::Get,
                    &token_url,
                    "application/json",
                    Some(&basic),
                    &target,
                    by,
                )?
            }
            None => {
                let token_url = realm.token_url(service, scope);
                self.send_with_retry(
                    Method::Get,
                    &token_url,
                    "application/json",
                    None,
                    &target,
                    by,
                )?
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

    pub(super) fn send_with_retry(
        &self,
        method: Method<'_>,
        url: &str,
        accept: &str,
        authorization: Option<&str>,
        target: &str,
        by: Deadline,
    ) -> Result<Response<ureq::Body>, String> {
        let mut backoff = Duration::from_millis(200);
        for attempt in 1..=MAX_ATTEMPTS {
            let Some(remaining) = by.remaining() else {
                return Err(format!(
                    "contacting {target} timed out after {OPERATION_TIMEOUT:?}"
                ));
            };
            let result = self.send_once(method, url, accept, authorization, remaining);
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
        authorization: Option<&str>,
        timeout: Duration,
    ) -> Result<Response<ureq::Body>, ureq::Error> {
        match method {
            Method::Head => {
                let mut req = self
                    .agent
                    .head(url)
                    .header("Accept", accept)
                    .config()
                    .timeout_global(Some(timeout))
                    .build();
                if let Some(auth) = authorization {
                    req = req.header("Authorization", auth);
                }
                req.call()
            }
            Method::Get => {
                let mut req = self
                    .agent
                    .get(url)
                    .header("Accept", accept)
                    .config()
                    .timeout_global(Some(timeout))
                    .build();
                if let Some(auth) = authorization {
                    req = req.header("Authorization", auth);
                }
                req.call()
            }
            Method::PostForm(body) => {
                let mut req = self
                    .agent
                    .post(url)
                    .header("Accept", accept)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .config()
                    .timeout_global(Some(timeout))
                    .build();
                if let Some(auth) = authorization {
                    req = req.header("Authorization", auth);
                }
                req.send(body)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Method<'a> {
    Head,
    Get,
    PostForm(&'a str),
}

fn is_transient(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            | ureq::Error::ConnectionFailed
            | ureq::Error::HostNotFound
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

fn parse_token_response(response: Response<ureq::Body>, realm: &str) -> Result<String, String> {
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_ERROR_BODY)
        .read_to_end(&mut body)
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
    code: String,
}

enum NotFoundBody {
    OciErrors(Vec<String>),
    Empty,
    Other,
}

fn read_not_found_body(
    response: Response<ureq::Body>,
    registry: &RegistryAddress,
) -> Result<NotFoundBody, String> {
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_ERROR_BODY)
        .read_to_end(&mut body)
        .map_err(|error| {
            format!("reading 404 response from registry `{registry}` failed: {error}")
        })?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(NotFoundBody::Empty);
    }
    match serde_json::from_slice::<ErrorBody>(&body) {
        Ok(parsed) => Ok(NotFoundBody::OciErrors(
            parsed.errors.into_iter().map(|e| e.code).collect(),
        )),
        Err(_) => Ok(NotFoundBody::Other),
    }
}

fn parse_pem_bundle(bytes: &[u8]) -> Vec<Certificate<'static>> {
    ureq::tls::parse_pem(bytes)
        .filter_map(Result::ok)
        .filter_map(|item| match item {
            PemItem::Certificate(cert) => Some(cert),
            _ => None,
        })
        .collect()
}

fn system_roots() -> Result<RootCerts, String> {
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
        return Ok(RootCerts::from(certs));
    }
    for path in SYSTEM_CA_BUNDLES {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let certs = parse_pem_bundle(&bytes);
        if !certs.is_empty() {
            return Ok(RootCerts::from(certs));
        }
    }
    Ok(RootCerts::WebPki)
}
