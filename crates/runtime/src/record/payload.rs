//! A payload that a record stores, read back by its digest.

use std::io;
use std::path::Path;

use decision::PayloadRef;
use schema::frame::MAX_BODY_BYTES;
use schema::ir::Sha256Digest;
use schema::sandbox::MAX_OP_PAYLOAD_BYTES;
use sha2::{Digest, Sha256};
use stdx::Context;

use super::{Stored, replace};

pub(crate) struct Payload {
    pub reference: PayloadRef,
    pub bytes: Vec<u8>,
}

impl Payload {
    pub(crate) fn store(
        &self,
        dir: &Path,
        exists: impl FnOnce(&Path) -> Result<bool, String>,
        apply: impl FnMut(replace::Step<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        let digest = self.reference.digest.hex();
        if exists(&dir.join(digest))? {
            return Ok(());
        }
        replace::replace(dir, digest, &self.bytes, apply)
    }
}

pub(crate) fn reference(bytes: &[u8]) -> PayloadRef {
    hashed(bytes.len(), Sha256::new_with_prefix(bytes))
}

fn hashed(size: usize, hash: Sha256) -> PayloadRef {
    let sha256: [u8; 32] = hash.finalize().into();
    PayloadRef {
        size: size as u64,
        digest: Sha256Digest::from(sha256),
    }
}

pub(crate) fn read(
    stored: &Stored,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> Result<Vec<u8>, String> {
    let size = stored.reference.size;
    let path = stored.path.display();
    if size > MAX_OP_PAYLOAD_BYTES {
        return Err(format!("{path} exceeds the payload limit"));
    }
    // Read one extra byte to reject a matching prefix with an appended tail.
    let limit = usize::try_from(size + 1).map_err(|error| error.to_string())?;
    let mut bytes = vec![0; limit];
    let mut used = 0;
    let mut hash = Sha256::new();
    loop {
        let chunk = &mut bytes[used..limit.min(used + MAX_BODY_BYTES)];
        match read(chunk) {
            Ok(0) => break,
            Ok(count) => {
                hash.update(&chunk[..count]);
                used += count;
                if used == limit {
                    return Err(format!("{path}: file exceeds the recorded payload size"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context(path),
        }
    }
    bytes.truncate(used);
    let read = hashed(used, hash);
    if read != stored.reference {
        let (PayloadRef { size, digest }, expected) = (read, &stored.reference);
        return Err(format!(
            "{path} holds {size} bytes of digest {}: expected the payload's {} bytes of digest {}",
            digest.as_str(),
            expected.size,
            expected.digest.as_str()
        ));
    }
    Ok(bytes)
}
