//! A controller as a client's configuration names it: its name, which its settings' `[deployment]`
//! gives too, and where its `sshd` listens.

use std::fmt;
use std::net::SocketAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// A controller's name, as a client's `[controllers.<name>]` names it.
///
/// It is the `name` of its settings' `[deployment]`: of a-z, 0-9 and `-`, starting with a
/// letter, so that it is never a run's id, and ending with no `-`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Name(String);

const MAX_CONTROLLER_NAME_BYTES: usize = 16;

impl TryFrom<String> for Name {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let bytes = name.as_bytes();
        let allowed =
            |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-';
        let fits = (1..=MAX_CONTROLLER_NAME_BYTES).contains(&bytes.len())
            && bytes.first().is_some_and(u8::is_ascii_lowercase)
            && bytes.last() != Some(&b'-')
            && bytes.iter().all(allowed);
        if !fits {
            return Err(format!(
                "`{}` is not a controller's name: give the `name` of its settings' `[deployment]`, \
                 1 to {MAX_CONTROLLER_NAME_BYTES} of a-z, 0-9 and `-`, starting with a letter and \
                 ending with no `-`",
                name.escape_debug()
            ));
        }
        Ok(Self(name))
    }
}

impl Name {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Name> for String {
    fn from(name: Name) -> Self {
        name.0
    }
}

impl AsRef<Path> for Name {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A host, by its name or its IP address, and a port: `host:port`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Address {
    /// A name of letters, digits, `.` and `-` that starts with a letter or a digit, or an IP
    /// address, without brackets, so never an option of `ssh`.
    host: String,
    port: u16,
}

impl TryFrom<String> for Address {
    type Error = String;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        let parsed = match address.parse::<SocketAddr>() {
            // An address's scope, as of a link-local IPv6 address, is no part of a host.
            Ok(SocketAddr::V6(socket)) if socket.scope_id() != 0 => None,
            Ok(socket) => Some((socket.ip().to_string(), socket.port())),
            Err(_) => address.rsplit_once(':').and_then(|(host, port)| {
                let bytes = host.as_bytes();
                let allowed =
                    |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-');
                let fits = bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                    && bytes.iter().all(allowed);
                fits.then_some((host.to_owned(), port.parse().ok()?))
            }),
        };
        match parsed {
            Some((host, port)) if port != 0 => Ok(Self { host, port }),
            _ => Err(format!(
                "`{}` is not a controller's address: give its host and the port of its `sshd`, \
                 such as `lab.example.org:2222` or `192.0.2.1:2222`",
                address.escape_debug()
            )),
        }
    }
}

impl Address {
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl From<Address> for String {
    fn from(address: Address) -> Self {
        address.to_string()
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { host, port } = self;
        if host.contains(':') {
            write!(f, "[{host}]:{port}")
        } else {
            write!(f, "{host}:{port}")
        }
    }
}
