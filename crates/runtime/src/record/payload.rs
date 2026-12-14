//! A payload that a record stores, read back by its digest.

use std::io;

use decision::PayloadRef;
use schema::frame::MAX_BODY_BYTES;
use schema::ir::Sha256Digest;
use schema::sandbox::MAX_OP_PAYLOAD_BYTES;
use sha2::{Digest, Sha256};
use stdx::Context;

use super::Stored;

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

pub(crate) fn read(stored: &Stored, mut source: impl io::Read) -> Result<Vec<u8>, String> {
    let mut payload = PayloadRead::new(stored)?;
    loop {
        let result = source.read(payload.buffer());
        if let Some(done) = payload.complete(stored, result) {
            return done;
        }
    }
}

pub(crate) struct PayloadRead {
    limit: usize,
    bytes: Vec<u8>,
    used: usize,
    hash: Sha256,
}

impl PayloadRead {
    pub(crate) fn new(stored: &Stored) -> Result<Self, String> {
        let size = stored.reference.size;
        if size > MAX_OP_PAYLOAD_BYTES {
            return Err(format!(
                "{} exceeds the payload limit",
                stored.path.display()
            ));
        }
        Ok(Self {
            // Read one extra byte to reject a matching prefix with an appended tail.
            limit: usize::try_from(size + 1).map_err(|error| error.to_string())?,
            bytes: Vec::new(),
            used: 0,
            hash: Sha256::new(),
        })
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(crate) fn offset(&self) -> u64 {
        self.used as u64
    }

    pub(crate) fn buffer(&mut self) -> &mut [u8] {
        // Queued opens need no buffer. Let log appends run between frames.
        if self.bytes.is_empty() {
            self.bytes = vec![0; self.limit];
        }
        &mut self.bytes[self.used..self.limit.min(self.used + MAX_BODY_BYTES)]
    }

    pub(crate) fn complete(
        &mut self,
        stored: &Stored,
        result: io::Result<usize>,
    ) -> Option<Result<Vec<u8>, String>> {
        let count = match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return None,
            Err(error) => return Some(Err(error).context(stored.path.display())),
            Ok(0) => return Some(self.finish(stored)),
            Ok(count) => count,
        };
        self.hash.update(&self.bytes[self.used..self.used + count]);
        self.used += count;
        (self.used == self.limit).then(|| {
            Err(format!(
                "{}: file exceeds the recorded payload size",
                stored.path.display()
            ))
        })
    }

    fn finish(&mut self, stored: &Stored) -> Result<Vec<u8>, String> {
        let read = hashed(self.used, std::mem::take(&mut self.hash));
        if read != stored.reference {
            let (PayloadRef { size, digest }, expected) = (read, &stored.reference);
            return Err(format!(
                "{} holds {size} bytes of digest {}: expected the payload's {} bytes of digest {}",
                stored.path.display(),
                digest.as_str(),
                expected.size,
                expected.digest.as_str()
            ));
        }
        self.bytes.truncate(self.used);
        Ok(std::mem::take(&mut self.bytes))
    }
}
