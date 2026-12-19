//! A request's body, which arrives in frames of its parts, up to the length that the request gives.

use std::io::{self, Cursor, Read};

use controller_link::stream::Part;
use controller_protocol::link::Ask;
use controller_protocol::link::store::{GROUP_BLOBS, Put, SMALL_BYTES, small};
use schema::frame;

/// Reads the body that `ask` buffers, before the request takes effect. A `Put` streams its own
/// body.
pub(super) fn buffered(ask: &Ask, input: &mut impl Read) -> io::Result<Vec<u8>> {
    let bytes = ask.buffered_bytes()?;
    let mut body = Vec::new();
    Parts::new(input, bytes as u64).read_to_end(&mut body)?;
    Ok(body)
}

pub(super) fn check_group(blobs: &[Put]) -> io::Result<()> {
    if !(2..=GROUP_BLOBS).contains(&blobs.len())
        || !blobs.iter().all(|blob| small(blob.from, blob.size_bytes))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "a group holds 2 to {GROUP_BLOBS} whole blobs of at most {SMALL_BYTES} bytes each"
            ),
        ));
    }
    Ok(())
}

/// The bytes of exactly one request, stopped at the next frame when its body is whole.
pub(super) struct Parts<'a, R> {
    input: &'a mut R,
    part: Cursor<Vec<u8>>,
    left: u64,
    broken: Option<io::ErrorKind>,
}

impl<'a, R: Read> Parts<'a, R> {
    pub(super) fn new(input: &'a mut R, bytes: u64) -> Self {
        Self {
            input,
            part: Cursor::new(Vec::new()),
            left: bytes,
            broken: None,
        }
    }

    /// Consumes a body left by a store error or a racing upload that finished first.
    pub(super) fn finish(mut self) -> io::Result<()> {
        if let Some(kind) = self.broken {
            return Err(kind.into());
        }
        io::copy(&mut self, &mut io::sink()).map(drop)
    }

    fn next_part(&mut self) -> io::Result<Vec<u8>> {
        let Some((Part, part)) = frame::read(self.input)? else {
            return Err(io::ErrorKind::UnexpectedEof.into());
        };
        if part.is_empty() || part.len() as u64 > self.left {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "a part of the request's body holds {} bytes: expected 1 to {}",
                    part.len(),
                    self.left
                ),
            ));
        }
        Ok(part)
    }
}

impl<R: Read> Read for Parts<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.left == 0 {
            return Ok(0);
        }
        if self.part.position() == self.part.get_ref().len() as u64 {
            let part = self
                .next_part()
                .inspect_err(|error| self.broken = Some(error.kind()))?;
            self.part = Cursor::new(part);
        }
        let read = self.part.read(buffer)?;
        self.left -= read as u64;
        Ok(read)
    }
}
