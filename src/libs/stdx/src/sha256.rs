use std::io::{self, Read, Write};

use sha2::{Digest as _, Sha256};

pub fn read(mut input: impl Read) -> io::Result<([u8; 32], u64)> {
    let mut hash = Writer::new(io::sink());
    let bytes = io::copy(&mut input, &mut hash)?;
    Ok((hash.finish(), bytes))
}

/// Hashes only the bytes the underlying writer accepted, including on short writes.
pub struct Writer<W> {
    inner: W,
    hash: Sha256,
}

impl<W> Writer<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
        }
    }

    pub fn finish(self) -> [u8; 32] {
        self.hash.finalize().into()
    }
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
