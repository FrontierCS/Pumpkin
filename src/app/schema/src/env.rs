use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ir::AbsolutePath;

/// An environment entry, written `NAME=value`. The name is a POSIX environment variable name,
/// and the value holds no NUL byte.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct EnvVar {
    name: String,
    value: String,
}

impl EnvVar {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

impl TryFrom<String> for EnvVar {
    type Error = String;

    fn try_from(entry: String) -> Result<Self, Self::Error> {
        let Some((name, value)) = entry.split_once('=') else {
            return Err(format!(
                "`{}` is not an environment entry: write `NAME=value`",
                entry.escape_debug()
            ));
        };
        let mut chars = name.chars();
        let valid_name = chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && chars.all(|char| char.is_ascii_alphanumeric() || char == '_');
        if !valid_name {
            return Err(format!(
                "`{}` is not a valid environment variable name: use A-Z, a-z, 0-9 and `_`, \
                 not starting with a digit",
                name.escape_debug()
            ));
        }
        if value.contains('\0') {
            return Err(format!(
                "the value of `{name}` holds a NUL byte: no value may"
            ));
        }
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }
}

impl From<EnvVar> for String {
    fn from(entry: EnvVar) -> Self {
        let EnvVar { name, value } = entry;
        format!("{name}={value}")
    }
}

/// Environment entries, each name set once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<EnvVar>", into = "Vec<EnvVar>")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Env(Vec<EnvVar>);

pub fn with_home(env: &Env, home: &AbsolutePath) -> Env {
    if env.0.iter().any(|entry| entry.name == "HOME") {
        return env.clone();
    }
    let default = EnvVar {
        name: "HOME".to_owned(),
        value: home.to_string(),
    };
    Env(std::iter::once(default)
        .chain(env.0.iter().cloned())
        .collect())
}

impl Env {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[EnvVar] {
        &self.0
    }
}

impl TryFrom<Vec<EnvVar>> for Env {
    type Error = String;

    fn try_from(entries: Vec<EnvVar>) -> Result<Self, Self::Error> {
        let mut names = BTreeSet::new();
        if let Some(entry) = entries.iter().find(|entry| !names.insert(entry.name())) {
            return Err(format!(
                "`{}` is set more than once: set each name once",
                entry.name()
            ));
        }
        Ok(Self(entries))
    }
}

impl From<Env> for Vec<EnvVar> {
    fn from(env: Env) -> Self {
        env.0
    }
}
