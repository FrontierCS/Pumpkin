use std::fmt;

use serde::{Deserialize, Serialize};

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

#[derive(Clone, Copy, Debug)]
pub(crate) struct Envelopes {
    pub(crate) deployment: &'static str,
    pub(crate) oldest: Version,
    pub(crate) newest: Version,
    pub(crate) update: &'static str,
}

impl Envelopes {
    const fn one_major(self) -> bool {
        self.oldest.major == self.newest.major && !self.oldest.later(self.newest)
    }
}

pub(crate) const EC2: Envelopes = Envelopes {
    deployment: "deploy/aws",
    oldest: Version { major: 2, minor: 0 },
    newest: Version { major: 2, minor: 0 },
    update: "the controller's admin applies this release's deploy/aws, which writes them",
};

pub(crate) const CONTAINERD: Envelopes = Envelopes {
    deployment: "deploy/containerd",
    oldest: Version { major: 3, minor: 0 },
    newest: Version { major: 3, minor: 0 },
    update: "the controller's admin upgrades the controller to this release, settings and all, as \
             deploy/containerd's README says",
};

const _: () = assert!(EC2.one_major() && CONTAINERD.one_major());

pub(crate) const DEPLOYMENT: &str = "deployment";

const MAX_DRAIN_REASON_CHARS: usize = 256;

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

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Drain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<DrainReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Envelope {
    Known(Version),
    Later { version: Version, newest: Version },
}

impl fmt::Display for Envelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(version) | Self::Later { version, .. } => version.fmt(f),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) envelope: Envelope,
    pub(crate) drain: Option<Drain>,
}

pub(crate) fn take(
    settings: &mut toml::Table,
    named: &str,
    envelopes: Envelopes,
) -> Result<Taken, String> {
    let envelope = envelope(settings, named, envelopes)?;
    if settings.remove(DEPLOYMENT).is_none() {
        return Err(no_deployment(named, envelopes));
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
    Ok(Taken { envelope, drain })
}

pub(crate) fn no_deployment(named: &str, envelopes: Envelopes) -> String {
    format!("{named} hold no `[deployment]`: {}", envelopes.update)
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

pub(crate) fn envelope(
    settings: &mut toml::Table,
    named: &str,
    envelopes: Envelopes,
) -> Result<Envelope, String> {
    let Envelopes {
        deployment,
        oldest,
        newest,
        update,
    } = envelopes;
    let Version { major, minor: _ } = oldest;
    let Some(value) = settings.remove("envelope") else {
        return Err(format!(
            "{named} name no `envelope`, where this release takes {deployment}'s {major}.x from \
             {oldest}: {update}"
        ));
    };
    let version = value.as_str().and_then(parse_version).ok_or_else(|| {
        format!(
            "{named} hold `envelope = {value}`, which is no envelope's version: expected one as \
             \"M.m\", such as \"{oldest}\""
        )
    })?;
    // A major removes or changes what an older release relies on. So a release refuses each major
    // but its own. Kubernetes likewise removes an API's elements only in a new version of its
    // group:
    // https://github.com/kubernetes/website/blob/b2fed83accab4d0a607783d21740e7de43551369/content/en/docs/reference/deprecation-policy.md#L53-L59
    if version.major > major {
        return Err(format!(
            "{named} are of {deployment}'s envelope {version}, a major that this release, which \
             takes {major}.x from {oldest}, doesn't know: raise `.pumpkinversion`, or run the \
             `pumpkin-admin`, of a release that takes {}.x",
            version.major
        ));
    }
    if oldest.later(version) {
        return Err(format!(
            "{named} are of {deployment}'s envelope {version}, older than this release takes, \
             {major}.x from {oldest}: {update}; until then, a member may keep a `.pumpkinversion` \
             of a release that takes {}.x",
            version.major
        ));
    }
    if version.later(newest) {
        return Ok(Envelope::Later { version, newest });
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
