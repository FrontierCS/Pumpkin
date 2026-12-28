use schema::ir::Sha256Digest;
use serde::Deserialize;

/// A `pumpkinversion` line, `<url> <sha256>`: where a release's archive is, and the checksum that it
/// must have.
#[derive(Debug, Deserialize)]
#[serde(try_from = "String")]
pub struct ReleasePin {
    pub url: String,
    pub sha256: Sha256Digest,
}

impl TryFrom<String> for ReleasePin {
    type Error = &'static str;

    fn try_from(line: String) -> Result<Self, Self::Error> {
        line.split_once(' ')
            .filter(|(url, _)| url.starts_with("https://"))
            .and_then(|(url, sha256)| {
                Some(Self {
                    url: url.to_owned(),
                    sha256: Sha256Digest::from_hex(sha256)?,
                })
            })
            .ok_or("the release isn't a `pumpkinversion` line, `<url> <sha256>`, with an https URL")
    }
}
