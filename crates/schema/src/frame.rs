//! Frames, the unit that a protocol of Pumpkin's programs carries.
//!
//! A frame is a message's length and its JSON, then a body's length and its bytes. Both
//! lengths are big-endian `u32`s, and both are capped, so that a reader never allocates more
//! than [`MAX_MESSAGE_BYTES`] plus [`MAX_BODY_BYTES`] for a frame. The encoding never changes,
//! as every version of the sandbox protocol keeps it ([`crate::sandbox`]).

use std::io::{self, Read, Write};
use std::mem;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// The largest message in a frame.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// The largest body in a frame. Files longer than this move in several frames.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Writes one frame, refusing a message or a body over its maximum.
pub fn write(writer: &mut impl Write, message: &impl Serialize, body: &[u8]) -> io::Result<()> {
    writer.write_all(&encode(message, body)?)?;
    writer.flush()
}

/// The bytes of one frame, for a writer that may need several turns to send it.
pub fn encode(message: &impl Serialize, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut frame = header(message, body.len())?;
    frame.extend_from_slice(body);
    Ok(frame)
}

/// Read one frame's worth of a file directly into its encoded body. The
/// reader's limit is the exact number of bytes left in the declared file.
pub fn encode_chunk(
    message: &impl Serialize,
    file: &mut io::Take<impl Read>,
) -> io::Result<Vec<u8>> {
    let len = usize::try_from(file.limit())
        .unwrap_or(usize::MAX)
        .min(MAX_BODY_BYTES);
    let mut frame = header(message, len)?;
    let start = frame.len();
    frame.resize(start + len, 0);
    file.read_exact(&mut frame[start..])?;
    Ok(frame)
}

fn header(message: &impl Serialize, size: usize) -> io::Result<Vec<u8>> {
    let message = serde_json::to_vec(message).map_err(io::Error::other)?;
    let message_len = encode_len(message.len(), MAX_MESSAGE_BYTES, "message")?;
    let body_len = encode_len(size, MAX_BODY_BYTES, "body")?;
    let mut frame = Vec::with_capacity(8 + message.len() + size);
    frame.extend_from_slice(&message_len);
    frame.extend_from_slice(&message);
    frame.extend_from_slice(&body_len);
    Ok(frame)
}

fn encode_len(len: usize, max: usize, what: &str) -> io::Result<[u8; 4]> {
    // A length that doesn't fit a u32 is over both caps, of at most 1 MiB.
    match u32::try_from(len) {
        Ok(encoded) if len <= max => Ok(encoded.to_be_bytes()),
        Ok(_) | Err(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the {what} is {len} bytes: a frame's {what} holds at most {max}"),
        )),
    }
}

/// Reads one frame, or `None` if the connection ended cleanly between frames. It refuses a length
/// over its cap, and a message that isn't JSON or is no `T`.
pub fn read<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>> {
    Decoder::default().read_one(reader)
}

/// One stream of frames arriving in pieces. The message must be a `T` before the
/// decoder accepts even the length of its body.
pub struct Decoder<T> {
    part: Part<T>,
    filled: usize,
    max_message: usize,
    max_body: usize,
    names: Option<[&'static str; 2]>,
}

enum Part<T> {
    MessageLength([u8; 4]),
    Message(Vec<u8>),
    BodyLength(T, [u8; 4]),
    Body(T, Vec<u8>),
}

#[derive(Clone, Copy)]
enum Input {
    Fragment,
    Available,
    Stream,
}

impl<T> Default for Decoder<T> {
    fn default() -> Self {
        Self {
            part: Part::MessageLength([0; 4]),
            filled: 0,
            max_message: MAX_MESSAGE_BYTES,
            max_body: MAX_BODY_BYTES,
            names: None,
        }
    }
}

impl<T: DeserializeOwned> Decoder<T> {
    pub(crate) fn named(max_message: usize, max_body: usize, names: [&'static str; 2]) -> Self {
        Self {
            max_message,
            max_body,
            names: Some(names),
            ..Self::default()
        }
    }

    /// Consumes up to one frame, leaving any following bytes in `input`.
    /// `None` means more bytes are needed. A decoding error ends the stream.
    pub fn push(&mut self, input: &mut &[u8]) -> io::Result<Option<(T, Vec<u8>)>> {
        self.fill(input, Input::Fragment)
    }

    /// Decode one frame from a nonblocking reader. A partial frame stays in
    /// the decoder across `WouldBlock`. Only EOF between frames returns `None`.
    pub fn available(&mut self, reader: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>> {
        self.fill(reader, Input::Available)
    }

    /// A peer may close the stream only between frames.
    pub fn eof(&self) -> io::Result<()> {
        if matches!(self.part, Part::MessageLength(_)) && self.filled == 0 {
            Ok(())
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }

    pub(crate) fn read_one(mut self, reader: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>> {
        self.fill(reader, Input::Stream)
    }

    // A slice can end anywhere. A nonblocking stream signals a pause with
    // WouldBlock, so a zero-byte read on either kind of stream means EOF.
    fn fill(&mut self, reader: &mut impl Read, input: Input) -> io::Result<Option<(T, Vec<u8>)>> {
        loop {
            let complete = match &mut self.part {
                Part::MessageLength(bytes) | Part::BodyLength(_, bytes) => {
                    fill_bytes(reader, bytes, &mut self.filled)?
                }
                Part::Message(bytes) | Part::Body(_, bytes) => match input {
                    Input::Fragment | Input::Available => {
                        fill_bytes(reader, bytes, &mut self.filled)?
                    }
                    Input::Stream => {
                        reader.read_exact(&mut bytes[self.filled..])?;
                        true
                    }
                },
            };
            if !complete {
                if !matches!(input, Input::Fragment) {
                    self.eof()?;
                }
                return Ok(None);
            }
            self.filled = 0;
            self.part = match mem::replace(&mut self.part, Part::MessageLength([0; 4])) {
                Part::MessageLength(len) => Part::Message(self.message_buffer(len)?),
                Part::Message(bytes) => Part::BodyLength(parse(&bytes)?, [0; 4]),
                Part::BodyLength(message, len) => Part::Body(message, self.body_buffer(len)?),
                Part::Body(message, body) => return Ok(Some((message, body))),
            };
        }
    }

    fn message_buffer(&self, len: [u8; 4]) -> io::Result<Vec<u8>> {
        let max = self.max_message;
        buffer(len, max, |len| match self.names {
            Some([the, a]) => format!("{the} is {len} bytes: {a} holds at most {max}"),
            None => format!("a frame's message is {len} bytes: it holds at most {max}"),
        })
    }

    fn body_buffer(&self, len: [u8; 4]) -> io::Result<Vec<u8>> {
        let max = self.max_body;
        buffer(len, max, |len| match self.names {
            Some([the, a]) if max == 0 => format!("{the} has a {len}-byte body: {a} has none"),
            Some([the, a]) => format!("{the}'s body is {len} bytes: {a}'s holds at most {max}"),
            None => format!("a frame's body is {len} bytes: it holds at most {max}"),
        })
    }
}

fn fill_bytes(reader: &mut impl Read, bytes: &mut [u8], filled: &mut usize) -> io::Result<bool> {
    while *filled < bytes.len() {
        match reader.read(&mut bytes[*filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => *filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

fn buffer(encoded: [u8; 4], max: usize, over: impl FnOnce(u32) -> String) -> io::Result<Vec<u8>> {
    let len = u32::from_be_bytes(encoded);
    let len = usize::try_from(len)
        .ok()
        .filter(|&len| len <= max)
        .ok_or_else(|| invalid_data(over(len)))?;
    Ok(vec![0; len])
}

fn parse<T: DeserializeOwned>(message: &[u8]) -> io::Result<T> {
    serde_json::from_slice(message).map_err(|error| {
        if error.is_syntax() || error.is_eof() {
            invalid_data(format!("a frame's message isn't JSON: {error}"))
        } else {
            invalid_data(error)
        }
    })
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}
