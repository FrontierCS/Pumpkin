use std::fmt;
use std::num::NonZeroU16;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// It starts with a letter, so that it is never a run's id.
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
                "`{}` is not a controller's name: give one of 1 to {MAX_CONTROLLER_NAME_BYTES} of \
                 a-z, 0-9 and `-`, starting with a letter and ending with no `-`",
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

/// `ssh://[user@]host[:port]`, as `ssh` takes it. Your `ssh` configuration applies, so the host may
/// be one that it names.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Address(String);

impl TryFrom<String> for Address {
    type Error = String;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        let name = |name: &str| {
            name.starts_with(|first: char| first.is_ascii_alphanumeric())
                && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
        };
        let fits = address.strip_prefix("ssh://").is_some_and(|rest| {
            let (user, host) =
                (rest.split_once('@')).map_or((None, rest), |(user, host)| (Some(user), host));
            let (host, port) =
                (host.split_once(':')).map_or((host, None), |(host, port)| (host, Some(port)));
            user.is_none_or(name)
                && name(host)
                && port.is_none_or(|port| port.parse::<NonZeroU16>().is_ok())
        });
        if !fits {
            return Err(format!(
                "`{}` is not a controller's address: give `ssh://[user@]host[:port]`, such as \
                 `ssh://pumpkin@lab.example.org:2222`",
                address.escape_debug()
            ));
        }
        Ok(Self(address))
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
