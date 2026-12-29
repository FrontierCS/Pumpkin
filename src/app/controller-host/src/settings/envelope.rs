use std::fmt;

use controller_protocol::link::HealthDrain;
use serde::{Deserialize, Serialize};

pub const NAMED: &str = "the controller's settings";

pub const OLDEST: Version = Version { major: 4, minor: 0 };

pub const NEWEST: Version = Version { major: 4, minor: 0 };

const _: () = assert!(OLDEST.major == NEWEST.major && !OLDEST.later(NEWEST));

const UPDATE: &str = "the controller's admin updates its deployment to this release, settings and \
                      all, as its guide says";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
}

impl Version {
    const fn later(self, than: Self) -> bool {
        self.major > than.major || (self.major == than.major && self.minor > than.minor)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

const MAX_DRAIN_REASON_CHARS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct DrainReason(String);

impl DrainReason {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DrainReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for DrainReason {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let trimmed = text.trim();
        if trimmed.is_empty()
            || text.chars().count() > MAX_DRAIN_REASON_CHARS
            || text.chars().any(char::is_control)
        {
            return Err(format!(
                "expected a non-empty single-line string of at most {MAX_DRAIN_REASON_CHARS} \
                 characters with no control characters"
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, expecting = "`{}` or `{ reason = \"...\" }`")]
pub struct Drain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<DrainReason>,
}

impl From<Drain> for HealthDrain {
    fn from(drain: Drain) -> Self {
        Self {
            reason: drain.reason.map(|reason| reason.as_str().to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Envelope {
    Known(Version),
    Later(Version),
}

impl fmt::Display for Envelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(version) | Self::Later(version) => version.fmt(f),
        }
    }
}

// A drain takes no new job and leaves those that run to end. Buildkite's agent stops gracefully
// this way:
// https://github.com/buildkite/agent/blob/13f7c6aba3164116caab64a84332676403d724a4/agent/agent_worker.go#L424-L428
pub fn drained(drain: &Drain) -> String {
    let why = drain
        .reason
        .as_ref()
        .map_or_default(|why| format!(" ({why})"));
    format!(
        "{NAMED} hold `drain`{why}: the controller's admin is draining it for a cutover, so it \
         starts no job while the jobs it runs end: run this one again once the admin has removed \
         `drain`"
    )
}

pub fn take(settings: &mut toml::Table) -> Result<Envelope, String> {
    let major = OLDEST.major;
    let Some(value) = settings.remove("envelope") else {
        return Err(format!(
            "{NAMED} name no `envelope`, where this release takes {major}.x from {OLDEST}: \
             {UPDATE}"
        ));
    };
    let version = value.as_str().and_then(parse_version).ok_or_else(|| {
        format!(
            "{NAMED} hold `envelope = {value}`, which is no envelope's version: expected one as \
             \"M.m\", such as \"{OLDEST}\""
        )
    })?;
    // A major removes or changes what an older release relies on. So a release refuses each major
    // but its own. Kubernetes likewise removes an API's elements only in a new version of its
    // group:
    // https://github.com/kubernetes/website/blob/b2fed83accab4d0a607783d21740e7de43551369/content/en/docs/reference/deprecation-policy.md#L53-L59
    if version.major > major {
        return Err(format!(
            "{NAMED} are of envelope {version}, a major that this release, which \
             takes {major}.x from {OLDEST}, doesn't know: take the launcher and \
             `.pumpkinversion`, or run the `pumpkin-admin`, of a release that takes {}.x",
            version.major
        ));
    }
    if OLDEST.later(version) {
        return Err(format!(
            "{NAMED} are of envelope {version}, older than this release takes, \
             {major}.x from {OLDEST}: {UPDATE}; until then, a member may keep the launcher and \
             `.pumpkinversion` of a release that takes {}.x",
            version.major
        ));
    }
    if version.later(NEWEST) {
        return Ok(Envelope::Later(version));
    }
    Ok(Envelope::Known(version))
}

fn parse_version(text: &str) -> Option<Version> {
    let (major, minor) = text.split_once('.')?;
    let number = |digits: &str| {
        let all = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
        all.then(|| digits.parse().ok()).flatten()
    };
    Some(Version {
        major: number(major)?,
        minor: number(minor)?,
    })
}
