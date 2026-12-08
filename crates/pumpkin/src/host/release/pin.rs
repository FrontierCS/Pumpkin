//! Release pin parsing (`<tag> <commit> <sha256>`).

use std::fmt;

use schema::ir::Sha256Digest;
use serde::Deserialize;

const MAX_TAG_BYTES: usize = 128;

/// A pinned Pumpkin release (`<tag> <commit> <sha256>`), matching `.pumpkinversion` and
/// `deploy/aws`'s `pumpkin_release`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct ReleasePin {
    tag: String,
    commit: String,
    sha256: Sha256Digest,
}

impl ReleasePin {
    pub(crate) fn tag(&self) -> &str {
        &self.tag
    }

    pub(crate) fn commit(&self) -> &str {
        &self.commit
    }

    pub(crate) fn sha256(&self) -> &Sha256Digest {
        &self.sha256
    }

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

pub(crate) fn valid_tag(tag: &str) -> bool {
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
