//! Both lengths of a frame are capped, so that a reader never allocates more than
//! [`MAX_MESSAGE_BYTES`] plus [`MAX_BODY_BYTES`] for a frame.

use std::io::{self, Read, Write};
use std::mem;

use serde::Serialize;
use serde::de::DeserializeOwned;

pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

pub const MAX_BODY_BYTES: usize = 1024 * 1024;

pub fn write(writer: &mut impl Write, message: &impl Serialize, body: &[u8]) -> io::Result<()> {
    writer.write_all(&encode(message, body)?)?;
    writer.flush()
}

pub fn encode(message: &impl Serialize, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut frame = header(message, body.len())?;
    frame.extend_from_slice(body);
    Ok(frame)
}

pub fn encode_chunk(
    message: &impl Serialize,
    input: &mut io::Take<impl Read>,
) -> io::Result<Vec<u8>> {
    let len = usize::try_from(input.limit())
        .unwrap_or(usize::MAX)
        .min(MAX_BODY_BYTES);
    let mut frame = header(message, len)?;
    let start = frame.len();
    frame.resize(start + len, 0);
    input.read_exact(&mut frame[start..])?;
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
    // A length that doesn't fit a u32 is over both caps.
    match u32::try_from(len) {
        Ok(encoded) if len <= max => Ok(encoded.to_be_bytes()),
        Ok(_) | Err(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the {what} is {len} bytes: a frame's {what} holds at most {max}"),
        )),
    }
}

pub fn read<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>> {
    Decoder::default().read_one(reader)
}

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

    pub fn push(&mut self, input: &mut &[u8]) -> io::Result<Option<(T, Vec<u8>)>> {
        self.fill(input, Input::Fragment)
    }

    pub(crate) fn available(&mut self, reader: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>> {
        self.fill(reader, Input::Available)
    }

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
