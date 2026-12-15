//! A single opaque payload keeps asset names out of Dockerfile syntax, context filters and
//! OCI whiteouts. Each manifest line is followed by a little-endian u64 size and the file.
use std::collections::BTreeMap;
use std::io::{BufRead, Read as _, Write};

use containerd::BindMount;
use schema::ir::{AbsolutePath, AssetFile, AssetFiles, AssetPath, Image, Sha256Digest};
use schema::sandbox::RelativePath;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub path: AssetPath,
    pub digest: Sha256Digest,
    pub image: Image,
}

pub fn pack<W: Write>(
    files: &AssetFiles,
    output: &mut W,
    mut fetch: impl FnMut(&AssetFile, &mut W) -> Result<(), String>,
) -> Result<(), String> {
    for (file, line) in files.manifest() {
        output
            .write_all(line.as_bytes())
            .and_then(|()| output.write_all(&file.size.to_le_bytes()))
            .map_err(|error| format!("writing the header for {}: {error}", file.path))?;
        fetch(file, output)?;
    }
    Ok(())
}

/// Write only into a fresh private directory. Expose it only after the entire manifest verifies.
pub fn unpack<W: Write>(
    mut input: impl BufRead,
    expected: &Sha256Digest,
    mut create: impl FnMut(&RelativePath) -> Result<W, String>,
) -> Result<(), String> {
    let mut manifest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut line = String::new();
    let mut count = 0;
    loop {
        line.clear();
        // Linux paths fit in PATH_MAX, plus the hash, separators and newline.
        let read = input
            .by_ref()
            .take(4096 + 67)
            .read_line(&mut line)
            .map_err(|error| format!("reading an asset header: {error}"))?;
        if read == 0 {
            break;
        }
        count += 1;
        if count > AssetFiles::MAX_FILES {
            return Err("too many files in an asset image".into());
        }
        manifest.update(line.as_bytes());
        let (hash, path) = line
            .strip_suffix('\n')
            .and_then(|line| line.split_once("  "))
            .ok_or("invalid asset manifest line")?;
        let hash = Sha256Digest::try_from(format!("sha256:{hash}"))?;
        let path = RelativePath::try_from(path.to_owned())?;
        let failed = |error| format!("unpacking asset file `{path}`: {error}");
        let mut size = [0; 8];
        input.read_exact(&mut size).map_err(failed)?;
        let mut remaining = u64::from_le_bytes(size);
        let mut file = create(&path)?;
        let mut content = Sha256::new();
        while remaining > 0 {
            let len = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            let chunk = &mut buffer[..len];
            input.read_exact(chunk).map_err(failed)?;
            content.update(&*chunk);
            file.write_all(chunk).map_err(failed)?;
            remaining -= len as u64;
        }
        if Sha256Digest::from(<[u8; 32]>::from(content.finalize())) != hash {
            return Err(format!(
                "asset file `{path}` does not match its pinned SHA-256"
            ));
        }
    }
    if Sha256Digest::from(<[u8; 32]>::from(manifest.finalize())) != *expected {
        return Err(format!("asset manifest does not match {expected}"));
    }
    Ok(())
}

pub fn asset_path(path: &AssetPath) -> Result<(), String> {
    containerd::asset_path(path)?;
    let path = path.as_str();
    let first = path
        .strip_prefix("/etc/")
        .and_then(|rest| rest.split('/').next());
    if path == "/etc" || matches!(first, Some("hosts" | "resolv.conf")) {
        return Err("each EC2 sandbox mounts /etc/hosts and /etc/resolv.conf: \
                    choose a path outside those mounts"
            .into());
    }
    Ok(())
}

pub fn mounts(
    role: &str,
    assets: &[Mount],
    mut prepare: impl FnMut(&str, &Sha256Digest) -> Result<AbsolutePath, String>,
) -> Result<Vec<BindMount>, String> {
    let mut mounts = Vec::new();
    let mut ready = BTreeMap::new();
    for asset in assets {
        asset_path(&asset.path)?;
        let source = match ready.entry(&asset.digest) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let (repository, _) = role.split_once('@').ok_or("expected a pinned role image")?;
                let image = format!("{repository}@{}", asset.image);
                entry.insert(prepare(&image, &asset.digest)?)
            }
        };
        mounts.push(BindMount {
            source: source.clone(),
            destination: AbsolutePath::from(&asset.path),
            read_only: true,
        });
    }
    Ok(mounts)
}
