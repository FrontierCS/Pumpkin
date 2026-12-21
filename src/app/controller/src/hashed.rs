use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};

use controller_protocol::link::MAX_REQUEST_BODY_BYTES;
use controller_protocol::manifest::{BLOB_BYTES, Blob, Kind, Manifest, file_sha256};
use schema::ir::Sha256Digest;
use stdx::Context as _;
use task::Input;

pub struct Hashed {
    pub manifest: Manifest,
    pub text: Vec<u8>,
    sources: BTreeMap<Sha256Digest, PathBuf>,
}

impl Hashed {
    pub fn shown(&self, digest: &Sha256Digest) -> String {
        self.sources.get(digest).map_or_else(
            || format!("the blob {}", digest.hex()),
            |path| path.display().to_string(),
        )
    }

    pub fn open(
        &self,
        digest: &Sha256Digest,
        from: u64,
        expected_bytes: u64,
    ) -> Result<File, String> {
        let path = self.sources.get(digest).ok_or_else(|| {
            format!(
                "the controller asked for an unknown blob {}: send the task again",
                digest.hex()
            )
        })?;
        let mut file = File::open(path).context(path.display())?;
        if file.metadata().context(path.display())?.len() != expected_bytes {
            return Err(format!(
                "{} changed since the task was hashed: send the task again",
                path.display()
            ));
        }
        file.seek(SeekFrom::Start(from)).context(path.display())?;
        Ok(file)
    }
}

pub fn hash(root: &Path, inputs: BTreeMap<String, Input>) -> Result<Hashed, String> {
    let mut entries = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for (path, input) in inputs {
        let kind = match input {
            Input::Directory => Kind::Directory,
            Input::File | Input::Executable => {
                let file = root.join(&path);
                let (digest, size_bytes) = file_sha256(&file)?;
                if size_bytes > BLOB_BYTES {
                    return Err(format!(
                        "{} holds {size_bytes} bytes, more than the {BLOB_BYTES} a send carries of one file: leave it out of the task",
                        file.display()
                    ));
                }
                sources.insert(digest.clone(), file);
                Kind::File(Blob {
                    digest,
                    size_bytes,
                    executable: input == Input::Executable,
                })
            }
        };
        entries.insert(schema::sandbox::RelativePath::try_from(path)?, kind);
    }
    let text = serde_json::to_vec(&entries).context("encoding the tree manifest")?;
    if text.len() > MAX_REQUEST_BODY_BYTES {
        return Err(format!(
            "the task's manifest is {} bytes, over the {MAX_REQUEST_BODY_BYTES}-byte limit: select fewer files with `image`'s `include`",
            text.len()
        ));
    }
    Ok(Hashed {
        text,
        manifest: Manifest(entries),
        sources,
    })
}
