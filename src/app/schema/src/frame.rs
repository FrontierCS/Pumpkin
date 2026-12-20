//! A frame carries a JSON message and a binary body. Each starts with a big-endian
//! byte count that the reader checks before allocating a buffer.

use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::decoder::Decoder;

pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

pub const MAX_BODY_BYTES: usize = 1024 * 1024;

pub fn write(writer: &mut impl Write, message: &impl Serialize, body: &[u8]) -> io::Result<()> {
    let mut frame = header(message, body.len())?;
    frame.extend_from_slice(body);
    writer.write_all(&frame)?;
    writer.flush()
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
