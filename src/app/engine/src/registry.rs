//! OCI image registries: configuration, credentials, and manifest lookup.

mod helper;
mod oci;

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU16;

use base64::Engine as _;
use schema::ir::{Image, Sha256Digest};
use serde::{Deserialize, Serialize};

pub use self::helper::{HELPER_ENVIRONMENT, docker_credential_key};
pub use self::oci::{Registry, is_plain_http, tag_digest};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Host {
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
    Dns(String),
}

impl Host {
    fn is_loopback(&self) -> bool {
        match self {
            Self::Ipv4(ip) => ip.is_loopback(),
            Self::Ipv6(ip) => ip.is_loopback(),
            Self::Dns(name) => name == "localhost",
        }
    }

    /// Parses a URI host (as returned by `http::uri::Authority::host()`, where IPv6 literals are
    /// bracketed).
    fn parse_uri_host(raw: &str) -> Option<Self> {
        if let Some(inside) = raw.strip_circumfix('[', ']') {
            return inside.parse::<Ipv6Addr>().ok().map(Self::Ipv6);
        }
        let lower = raw.to_ascii_lowercase();
        if let Ok(ip) = lower.parse::<Ipv4Addr>() {
            return Some(Self::Ipv4(ip));
        }
        valid_dns_host(&lower).then_some(Self::Dns(lower))
    }
}

/// An OCI registry's `host` or `host:port`, with no scheme or path, such as `ghcr.io` or an ECR
/// endpoint. Hostnames are lowercase and IPv6 literals are canonicalized.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct RegistryAddress {
    authority: String,
    host: Host,
    port: Option<NonZeroU16>,
}

impl RegistryAddress {
    fn as_str(&self) -> &str {
        &self.authority
    }

    /// The lowercase host, without IPv6 brackets or `:port`.
    pub fn host(&self) -> &str {
        match &self.host {
            Host::Dns(name) => name,
            Host::Ipv4(_) => match self.port {
                Some(_) => self
                    .authority
                    .split_once(':')
                    .map_or(&self.authority, |(h, _)| h),
                None => &self.authority,
            },
            Host::Ipv6(_) => {
                let end = self.authority.find(']').unwrap_or(self.authority.len());
                &self.authority[1..end]
            }
        }
    }

    #[cfg(test)]
    fn is_loopback(&self) -> bool {
        self.host.is_loopback()
    }
}

pub fn tcp_address(authority: &str) -> Result<RegistryAddress, &'static str> {
    let address =
        RegistryAddress::try_from(authority.to_owned()).map_err(|_| "invalid tcp host or port")?;
    if address.port.is_none() {
        return Err("tcp address must include a port");
    }
    Ok(address)
}

impl fmt::Display for RegistryAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.authority)
    }
}

impl From<RegistryAddress> for String {
    fn from(address: RegistryAddress) -> Self {
        address.authority
    }
}

impl TryFrom<String> for RegistryAddress {
    type Error = String;

    fn try_from(authority: String) -> Result<Self, Self::Error> {
        let refused = |why: &str| {
            format!(
                "`{}` is not a registry address ({why}): give a host or `host:port` such as \
                 `ghcr.io` or `123456789012.dkr.ecr.us-west-1.amazonaws.com`",
                authority.escape_debug()
            )
        };
        if authority.is_empty() {
            return Err(refused("empty"));
        }
        if authority.contains("://") {
            return Err(refused("must not include a scheme"));
        }
        if authority.contains(['/', '?', '#', '@'])
            || authority.bytes().any(|b| !b.is_ascii_graphic())
        {
            return Err(refused("must be a host or `host:port` alone"));
        }
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let Some((inside, after)) = rest.split_once(']') else {
                return Err(refused("unclosed IPv6 bracket"));
            };
            let ip: Ipv6Addr = inside
                .parse()
                .map_err(|_| refused("invalid IPv6 address"))?;
            let port = match after {
                "" => None,
                rest => match rest.strip_prefix(':') {
                    Some(port) => Some(port),
                    None => return Err(refused("unexpected characters after `]`")),
                },
            };
            (Host::Ipv6(ip), port)
        } else {
            let (raw_host, port) = match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority.as_str(), None),
            };
            if raw_host.contains(':') {
                return Err(refused("bracket IPv6 addresses, such as `[::1]:5000`"));
            }
            let lower = raw_host.to_ascii_lowercase();
            let host = if let Ok(ip) = lower.parse::<Ipv4Addr>() {
                Host::Ipv4(ip)
            } else if valid_dns_host(&lower) {
                Host::Dns(lower)
            } else {
                return Err(refused("invalid host name"));
            };
            (host, port)
        };
        let port = port.map(|p| parse_port(p).map_err(refused)).transpose()?;
        let normalized = match (&host, port) {
            (Host::Ipv6(ip), Some(p)) => format!("[{ip}]:{p}"),
            (Host::Ipv6(ip), None) => format!("[{ip}]"),
            (Host::Ipv4(ip), Some(p)) => format!("{ip}:{p}"),
            (Host::Ipv4(ip), None) => ip.to_string(),
            (Host::Dns(name), Some(p)) => format!("{name}:{p}"),
            (Host::Dns(name), None) => name.clone(),
        };
        Ok(Self {
            authority: normalized,
            host,
            port,
        })
    }
}

fn parse_port(port: &str) -> Result<NonZeroU16, &'static str> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err("port must be digits");
    }
    let parsed: u16 = port
        .parse()
        .map_err(|_| "port must be between 1 and 65535")?;
    NonZeroU16::new(parsed).ok_or("port must be between 1 and 65535")
}

fn valid_dns_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels
        .last()
        .is_none_or(|last| last.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    labels.into_iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    })
}

/// An OCI repository name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct RepositoryName(String);

impl RepositoryName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepositoryName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<RepositoryName> for String {
    fn from(name: RepositoryName) -> Self {
        name.0
    }
}

impl TryFrom<String> for RepositoryName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        let component = |component: &str| {
            component.starts_with(word)
                && component.ends_with(word)
                && component.split(word).all(|separator| {
                    matches!(separator, "." | "_" | "__") || separator.bytes().all(|b| b == b'-')
                })
        };
        if !(1..=255).contains(&name.len()) || !name.split('/').all(component) {
            return Err(format!(
                "`{}` is not an OCI repository name: use lowercase letters and digits split by \
                 `/`, `.`, `_`, `__`, or `-`, such as `pumpkin/roles`",
                name.escape_debug()
            ));
        }
        Ok(Self(name))
    }
}

/// The suffix of a Docker credential helper, `docker-credential-<name>` on `PATH`, such as
/// `ecr-login` or `gcr`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CredentialHelper(String);

impl CredentialHelper {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn program(&self) -> String {
        format!("docker-credential-{}", self.0)
    }
}

impl fmt::Display for CredentialHelper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<CredentialHelper> for String {
    fn from(helper: CredentialHelper) -> Self {
        helper.0
    }
}

impl TryFrom<String> for CredentialHelper {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let valid = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !valid {
            return Err(format!(
                "`{}` is not a credential helper name: give the suffix of \
                 `docker-credential-<name>`, such as `ecr-login`",
                name.escape_debug()
            ));
        }
        Ok(Self(name))
    }
}

/// A validated OCI image tag (`[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Tag(String);

impl From<&Image> for Tag {
    fn from(image: &Image) -> Self {
        Self(image.hex().to_owned())
    }
}

impl From<&Sha256Digest> for Tag {
    fn from(digest: &Sha256Digest) -> Self {
        Self(digest.hex().to_owned())
    }
}

impl fmt::Display for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<Tag> for String {
    fn from(tag: Tag) -> Self {
        tag.0
    }
}

impl TryFrom<String> for Tag {
    type Error = String;

    fn try_from(tag: String) -> Result<Self, Self::Error> {
        let bytes = tag.as_bytes();
        let valid = (1..=128).contains(&bytes.len())
            && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
            && bytes[1..]
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !valid {
            return Err(format!(
                "`{}` is not an OCI tag: use 1 to 128 ASCII letters, digits, `.`, `_`, or `-`, \
                 starting with a letter, digit, or `_`",
                tag.escape_debug()
            ));
        }
        Ok(Self(tag))
    }
}

// Without `deny_unknown_fields`, so a controller's settings may add keys in a later minor envelope.
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct RegistryConfig {
    /// Where its images are pushed and pulled.
    pub address: RegistryAddress,
    /// The credential helper that gives its logins.
    pub credential_helper: Option<CredentialHelper>,
    /// A repository for shared build-context images.
    pub cache: Option<RepositoryName>,
}

/// Credentials returned by a registry credential helper. Its `Debug` hides secrets.
struct Login {
    credentials: Credentials,
}

enum Credentials {
    Basic { username: String, password: String },
    IdentityToken(String),
}

impl Credentials {
    fn basic_header(username: &str, password: &str) -> String {
        let auth =
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
        format!("Basic {auth}")
    }
}

impl Login {
    fn basic(username: String, password: String) -> Result<Self, String> {
        if username.contains(':') {
            return Err("registry username must not contain `:`".to_owned());
        }
        if password.is_empty() {
            return Err("registry password must not be empty".to_owned());
        }
        Ok(Self {
            credentials: Credentials::Basic { username, password },
        })
    }

    fn identity_token(token: String) -> Result<Self, String> {
        if token.is_empty() {
            return Err("registry identity token must not be empty".to_owned());
        }
        Ok(Self {
            credentials: Credentials::IdentityToken(token),
        })
    }

    fn credentials(&self) -> &Credentials {
        &self.credentials
    }
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Login");
        match &self.credentials {
            Credentials::Basic { username, .. } => {
                s.field("username", username);
            }
            Credentials::IdentityToken(_) => {
                s.field("kind", &"identity_token");
            }
        }
        s.finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialHelper, Login, RegistryAddress, RegistryConfig};
    use crate::Registry;

    fn address(raw: &str) -> RegistryAddress {
        RegistryAddress::try_from(raw.to_owned()).unwrap()
    }

    #[test]
    fn addresses_know_their_loopback() {
        for (raw, loopback) in [
            ("ghcr.io", false),
            ("localhost:5000", true),
            ("127.0.0.1:5000", true),
            ("[::1]", true),
            ("[0:0:0:0:0:0:0:1]:5000", true),
        ] {
            assert_eq!(address(raw).is_loopback(), loopback, "{raw}");
        }
        for ok in ["ecr-login", "gcr", "pass_helper.v1"] {
            let helper = CredentialHelper::try_from(ok.to_owned()).unwrap();
            assert_eq!(helper.program(), format!("docker-credential-{ok}"));
        }
    }

    #[test]
    fn plain_http_only_reaches_loopback() {
        let config = |raw: &str| RegistryConfig {
            address: address(raw),
            credential_helper: None,
            cache: None,
        };
        assert!(Registry::loopback_http(config("127.0.0.1:5000")).is_ok());
        let refused = Registry::loopback_http(config("ghcr.io")).unwrap_err();
        assert!(refused.contains("loopback"), "{refused}");
    }

    #[test]
    fn logins_refuse_malformed_credentials() {
        assert!(Login::basic("alice:bob".into(), "pw".into()).is_err());
        assert!(Login::basic("alice".into(), String::new()).is_err());
        assert!(Login::identity_token("tok".into()).is_ok());
        assert!(Login::identity_token(String::new()).is_err());
        let login = Login::basic("alice".into(), "super-secret".into()).unwrap();
        assert!(!format!("{login:?}").contains("super-secret"));
    }
}
