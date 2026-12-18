//! Parsers for the controller settings' envelope version and drain state.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A version of the envelope, of the major that this build takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) major: u32,
    pub(crate) minor: u32,
}

impl Version {
    pub(crate) const fn later(self, than: Self) -> bool {
        self.major > than.major || (self.major == than.major && self.minor > than.minor)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// The oldest envelope that this build takes. It takes any later minor of its major too.
pub(crate) const OLDEST: Version = Version { major: 2, minor: 0 };

/// The newest envelope whose keys this build knows.
pub(crate) const NEWEST: Version = Version { major: 2, minor: 0 };

#[expect(
    clippy::missing_assert_message,
    reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
              xtask/tests/it/tidy_repository/exempt.rs lists"
)]
const _: () = assert!(OLDEST.major == NEWEST.major && !OLDEST.later(NEWEST));

pub(crate) const DEPLOYMENT: &str = "deployment";

const MAX_DRAIN_REASON_CHARS: usize = 256;

/// A validated single-line note explaining why the controller is draining.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub(crate) struct DrainReason(String);

impl DrainReason {
    pub(crate) fn as_str(&self) -> &str {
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

/// Active drain state from a controller's settings (`drain = {}` or `drain = { reason = "..." }`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Drain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<DrainReason>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) version: Version,
    pub(crate) drain: Option<Drain>,
}

/// Removes `envelope`, `[deployment]`, and optional `drain` from `settings`.
pub(crate) fn take(settings: &mut toml::Table, named: &str) -> Result<Taken, String> {
    let version = envelope(settings, named)?;
    // Unread, as the table is the host's, so that a change to it needs no new envelope.
    if settings.remove(DEPLOYMENT).is_none() {
        return Err(no_deployment(named));
    }
    let drain = match settings.remove("drain") {
        None => None,
        Some(value) => Some(value.try_into().map_err(|error: toml::de::Error| {
            format!(
                "{named} hold invalid `drain`: {}: expected `{{}}` or `{{ reason = \"...\" }}`",
                error.to_string().trim_end()
            )
        })?),
    };
    Ok(Taken { version, drain })
}

pub(crate) fn no_deployment(named: &str) -> String {
    format!(
        "{named} hold no `[deployment]`: the controller's admin applies this release's \
         deploy/aws, which writes it, or writes it as deploy/containerd's README says"
    )
}

// A drain takes no new job and leaves those that run to end. Buildkite's agent stops gracefully
// this way:
// https://github.com/buildkite/agent/blob/13f7c6aba3164116caab64a84332676403d724a4/agent/agent_worker.go#L424-L428
pub(crate) fn drained(named: &str, drain: &Drain) -> String {
    let why = drain
        .reason
        .as_ref()
        .map_or_else(String::new, |why| format!(" ({why})"));
    format!(
        "{named} hold `drain`{why}: the controller's admin is draining it for a cutover, so it \
         starts no job while the jobs it runs end: run this one again once the admin has removed \
         `drain`"
    )
}

pub(crate) fn envelope(settings: &mut toml::Table, named: &str) -> Result<Version, String> {
    let Version { major, minor: _ } = OLDEST;
    let Some(value) = settings.remove("envelope") else {
        return Err(format!(
            "{named} name no `envelope`, where this release takes {major}.x from {OLDEST}: the \
             controller's admin updates the controller's deployment to this release, which writes \
             it"
        ));
    };
    let version = value.as_str().and_then(parse_version).ok_or_else(|| {
        format!(
            "{named} hold `envelope = {value}`, which is no envelope's version: expected one as \
             \"M.m\", such as \"{OLDEST}\""
        )
    })?;
    // A major removes or changes what an older release relies on. So a release refuses each major
    // but its own. Kubernetes likewise removes an API's elements only in a new version of its
    // group:
    // https://github.com/kubernetes/website/blob/b2fed83accab4d0a607783d21740e7de43551369/content/en/docs/reference/deprecation-policy.md#L53-L59
    if version.major > major {
        return Err(format!(
            "{named} are of envelope {version}, a major that this release, of envelope {major}.x \
             from {OLDEST}, doesn't know: raise `.pumpkinversion`, or run the `pumpkin-admin`, of \
             a release that takes {}.x",
            version.major
        ));
    }
    if OLDEST.later(version) {
        return Err(format!(
            "{named} are of envelope {version}, older than this release takes, {major}.x from \
             {OLDEST}: the controller's admin updates the controller's deployment to this \
             release, which writes {NEWEST}"
        ));
    }
    Ok(version)
}

fn parse_version(text: &str) -> Option<Version> {
    let (major, minor) = text.split_once('.')?;
    let number = |digits: &str| {
        // `u32`'s parse would take a sign too.
        let all = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
        all.then(|| digits.parse().ok()).flatten()
    };
    Some(Version {
        major: number(major)?,
        minor: number(minor)?,
    })
}
