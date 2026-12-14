//! Resolve an exported image from registry tags or BuildKit metadata.

use std::fmt::Display;

use schema::ir::Image;
use serde::Deserialize;

/// A cache hit requires the same manifest at every target. Each target
/// displays as `registry/repository`, without the build tag.
pub fn lookup<T: Display>(
    tag: &str,
    targets: impl IntoIterator<Item = T>,
    mut probe: impl FnMut(&T) -> Result<Option<Image>, String>,
) -> Result<Option<Image>, String> {
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for target in targets {
        let Some(digest) = probe(&target)? else {
            missing.push(target);
            continue;
        };
        if let Some((known, expected)) = present.first()
            && expected != &digest
        {
            return Err(format!(
                "targets `{known}:{tag}` ({expected}) and `{target}:{tag}` ({digest}) hold \
                 different manifests for the same build inputs: re-tag or remove one so both \
                 repositories agree"
            ));
        }
        present.push((target, digest));
    }
    if !missing.is_empty() && !present.is_empty() {
        let held = present
            .iter()
            .map(|(target, digest)| format!("`{target}:{tag}` ({digest})"))
            .collect::<Vec<_>>()
            .join(", ");
        let absent = missing
            .into_iter()
            .map(|target| format!("`{target}:{tag}`"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "tag `{tag}` is already present in {held} but missing from {absent}: copy that \
             manifest to each missing repository or remove the existing tag before rebuilding"
        ));
    }
    Ok(present.into_iter().next().map(|(_, digest)| digest))
}

pub fn parse_metadata_digest(bytes: &[u8], path: impl Display) -> Result<Image, String> {
    #[derive(Deserialize)]
    struct MetadataFile {
        #[serde(rename = "containerimage.digest")]
        digest: Option<String>,
    }

    let parsed: MetadataFile = serde_json::from_slice(bytes).map_err(|error| {
        format!("the metadata `buildctl build` wrote to {path} isn't valid JSON: {error}")
    })?;
    let Some(digest) = parsed.digest else {
        return Err(format!(
            "the metadata `buildctl build` wrote to {path} has no `containerimage.digest`"
        ));
    };
    Image::try_from(digest.trim().to_owned())
}
