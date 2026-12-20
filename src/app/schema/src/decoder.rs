use std::io::{self, Read};

use serde::de::DeserializeOwned;

use crate::frame::{MAX_BODY_BYTES, MAX_MESSAGE_BYTES};

pub struct Decoder {
    max_message: usize,
    max_body: usize,
    names: Option<[&'static str; 2]>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            max_message: MAX_MESSAGE_BYTES,
            max_body: MAX_BODY_BYTES,
            names: None,
        }
    }
}

impl Decoder {
    pub fn named(max_message: usize, max_body: usize, names: [&'static str; 2]) -> Self {
        Self {
            max_message,
            max_body,
            names: Some(names),
        }
    }

    pub fn read_one<T: DeserializeOwned>(
        self,
        reader: &mut impl Read,
    ) -> io::Result<Option<(T, Vec<u8>)>> {
        // Only EOF before the first length is a clean end of the stream.
        let mut length = [0; 4];
        let filled = loop {
            match reader.read(&mut length) {
                Ok(0) => return Ok(None),
                Ok(n) => break n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        };
        reader.read_exact(&mut length[filled..])?;
        let mut message = self.message_buffer(length)?;
        reader.read_exact(&mut message)?;
        let message = parse(&message)?;
        reader.read_exact(&mut length)?;
        let mut body = self.body_buffer(length)?;
        reader.read_exact(&mut body)?;
        Ok(Some((message, body)))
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
