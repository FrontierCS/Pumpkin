//! Pure parsers for the controller settings' envelope version, drain fields, and release pin.

use std::fmt;

use schema::ir::Sha256Digest;
use serde::Deserialize;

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

// The newest envelope whose keys this build knows: 2.1 adds optional `drain_reason` and
// `[deployment].release`.
pub(crate) const NEWEST: Version = Version { major: 2, minor: 1 };

const _: () = assert!(OLDEST.major == NEWEST.major && !OLDEST.later(NEWEST));

pub(crate) const DEPLOYMENT: &str = "deployment";

const MAX_DRAIN_REASON_CHARS: usize = 256;
const MAX_TAG_BYTES: usize = 128;

/// A pinned Pumpkin release (`<tag> <commit> <sha256>`), matching `.pumpkinversion` and
/// `deploy/aws`'s `pumpkin_release`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct ReleasePin {
    pub(crate) tag: String,
    pub(crate) commit: String,
    pub(crate) sha256: Sha256Digest,
}

impl ReleasePin {
    /// Parses a single `<tag> <commit> <sha256>` line without trailing newline.
    pub(crate) fn parse(line: &str) -> Result<Self, String> {
        let mut parts = line.split(' ');
        let (Some(tag), Some(commit), Some(sha256), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!(
                "`{}` is not `<tag> <commit> <sha256>`: expected a `pumpkinversion` line",
                line.escape_debug()
            ));
        };
        if !valid_tag(tag) {
            return Err(format!(
                "release tag `{}` is invalid: expected 1 to {MAX_TAG_BYTES} of letters, digits, \
                 `.`, `_`, and `-`, starting with a letter or digit",
                tag.escape_debug()
            ));
        }
        if !is_lower_hex(commit, 40) {
            return Err(format!(
                "release commit `{}` is invalid: expected 40 lowercase hexadecimal digits",
                commit.escape_debug()
            ));
        }
        let sha256 = Sha256Digest::try_from(format!("sha256:{sha256}")).map_err(|_| {
            format!(
                "release checksum `{}` is invalid: expected 64 lowercase hexadecimal digits",
                sha256.escape_debug()
            )
        })?;
        Ok(Self {
            tag: tag.to_owned(),
            commit: commit.to_owned(),
            sha256,
        })
    }

    /// Parses a `.pin` file's contents, trimming a single trailing line ending.
    pub(crate) fn parse_file(text: &str) -> Result<Self, String> {
        let trimmed = text.strip_suffix('\n').unwrap_or(text);
        let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
        Self::parse(trimmed)
    }
}

impl TryFrom<String> for ReleasePin {
    type Error = String;

    fn try_from(line: String) -> Result<Self, Self::Error> {
        Self::parse(&line)
    }
}

impl fmt::Display for ReleasePin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.tag, self.commit, self.sha256.hex())
    }
}

fn valid_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_TAG_BYTES
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What [`take`] removes from a controller's settings, besides `[deployment]`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) version: Version,
    pub(crate) draining: bool,
    pub(crate) drain_reason: Option<String>,
}

/// Removes `envelope`, `[deployment]`, `draining`, and `drain_reason` from `settings`.
/// Fails unless the envelope version is accepted, `[deployment]` is present, `draining` is a
/// boolean, and `drain_reason` (if set) is a non-empty single-line string of at most 256 chars.
pub(crate) fn take(settings: &mut toml::Table, named: &str) -> Result<Taken, String> {
    let version = envelope(settings, named)?;
    // Unread, as the table is the host's, so that a change to it needs no new envelope.
    if settings.remove(DEPLOYMENT).is_none() {
        return Err(no_deployment(named));
    }
    let draining = match settings.remove("draining") {
        None => false,
        Some(value) => value.as_bool().ok_or_else(|| {
            format!("{named} hold `draining = {value}`: expected `true` or `false`")
        })?,
    };
    let drain_reason = match settings.remove("drain_reason") {
        None => None,
        Some(value) => Some(parse_drain_reason(&value, named)?),
    };
    Ok(Taken {
        version,
        draining,
        drain_reason,
    })
}

fn parse_drain_reason(value: &toml::Value, named: &str) -> Result<String, String> {
    let Some(text) = value.as_str() else {
        return Err(format!(
            "{named} hold `drain_reason = {value}`: expected a non-empty single-line string of at \
             most {MAX_DRAIN_REASON_CHARS} characters"
        ));
    };
    let trimmed = text.trim();
    if trimmed.is_empty()
        || text.chars().count() > MAX_DRAIN_REASON_CHARS
        || text.chars().any(char::is_control)
    {
        return Err(format!(
            "{named} hold invalid `drain_reason`: expected a non-empty single-line string of at \
             most {MAX_DRAIN_REASON_CHARS} characters with no control characters"
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn no_deployment(named: &str) -> String {
    format!(
        "{named} hold no `[deployment]`: the controller's admin applies this release's \
         deploy/aws, which writes it, or writes it as deploy/containerd's README says"
    )
}

/// Formats the refusal message when `named` is draining, including `reason` on one line if set.
// A drain takes no new job and leaves those that run to end. Buildkite's agent stops gracefully
// this way:
// https://github.com/buildkite/agent/blob/13f7c6aba3164116caab64a84332676403d724a4/agent/agent_worker.go#L424-L428
pub(crate) fn drained(named: &str, reason: Option<&str>) -> String {
    let why = reason
        .map(sanitize_single_line)
        .filter(|why| !why.is_empty())
        .map_or_else(String::new, |why| format!(" ({why})"));
    format!(
        "{named} hold `draining = true`{why}: the controller's admin is draining it for a \
         cutover, so it starts no job while the jobs it runs end: run this one again once the \
         admin has set `draining = false`"
    )
}

pub(crate) fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Removes and validates `envelope` from `settings`.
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
