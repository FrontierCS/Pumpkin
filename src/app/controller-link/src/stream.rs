use std::io::{self, Read, Write};

use schema::frame;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The head of an answer, or of a refusal.
#[derive(Serialize, Deserialize)]
// The whole of serde's message for a head that is neither, which would otherwise name this type.
#[serde(tag = "type", rename_all = "snake_case")]
#[serde(expecting = "it is neither an answer to the request nor a refusal")]
pub enum Head<H> {
    /// Nothing took effect, or, in a streamed answer, nothing after the items before it, for the
    /// reason that `message` gives, with what to do.
    Refused { message: String },
    /// The answer's head, which carries its tag itself.
    #[serde(untagged)]
    Answered(H),
}

/// Why a link gave no answer.
#[derive(Debug)]
pub enum Unanswered {
    /// The frames ended before what was asked for was whole, as when the connection is cut: how.
    /// A repeatable request may be asked again over another link.
    Unreached(String),
    /// `ssh` didn't run, or what arrived is no frame that `serve` sends, which asking again would
    /// meet again: why.
    Failed(String),
}

pub fn refuse(output: &mut impl Write, message: String) -> io::Result<()> {
    frame::write(output, &Head::<()>::Refused { message }, &[])
}

/// The message of each frame of a request or answer's multipart body.
#[derive(Serialize, Deserialize)]
pub struct Part;

pub fn write_parts(output: &mut impl Write, body: &[u8]) -> io::Result<()> {
    for part in body.chunks(frame::MAX_BODY_BYTES) {
        frame::write(output, &Part, part)?;
    }
    Ok(())
}

/// The body of an answer whose head gives it as of `body_bytes`.
pub fn read_body(input: &mut impl Read, body_bytes: u64) -> Result<Vec<u8>, Unanswered> {
    if body_bytes > crate::MAX_ANSWER_BODY_BYTES {
        return Err(Unanswered::Failed(format!(
            "its answer's body is of {body_bytes} bytes: expected {} MiB at most",
            crate::MAX_ANSWER_BODY_BYTES / 1024 / 1024
        )));
    }
    let mut body = Vec::new();
    while (body.len() as u64) < body_bytes {
        let (Part, part) = crate::read(input, "the answer's body")?;
        let left = body_bytes - body.len() as u64;
        if part.is_empty() || part.len() as u64 > left {
            return Err(Unanswered::Failed(format!(
                "a part of its answer's body is of {} bytes: expected 1 to {left}, what is \
                 left of the body that the answer gives",
                part.len()
            )));
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

pub mod json {
    use std::io::{self, Read, Write};

    use schema::frame;
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use super::Unanswered;

    pub fn write<H: Serialize>(
        output: &mut impl Write,
        head: impl FnOnce(u64) -> H,
        value: &impl Serialize,
    ) -> io::Result<()> {
        let body = serde_json::to_vec(value)?;
        frame::write(output, &head(body.len() as u64), &[])?;
        super::write_parts(output, &body)
    }

    pub fn read<T: DeserializeOwned>(
        input: &mut impl Read,
        body_bytes: u64,
        what: &str,
    ) -> Result<T, Unanswered> {
        let body = super::read_body(input, body_bytes)?;
        serde_json::from_slice(&body)
            .map_err(|error| Unanswered::Failed(format!("{what} doesn't read: {error}")))
    }
}

/// An item with any payload in separate frames, or the peer's refusal at that point.
pub fn item_head<H: DeserializeOwned>(
    input: &mut impl Read,
) -> Result<Result<H, String>, Unanswered> {
    match crate::item(input)? {
        Ok((head, body)) if body.is_empty() => Ok(Ok(head)),
        Ok((_, body)) => Err(Unanswered::Failed(format!(
            "an item of its answer has a {}-byte body: expected none",
            body.len()
        ))),
        Err(message) => Ok(Err(message)),
    }
}

/// The message of the next frame, which has no body. `what` names it.
pub fn head<T: DeserializeOwned>(input: &mut impl Read, what: &str) -> Result<T, Unanswered> {
    let (message, body) = crate::read(input, what)?;
    if !body.is_empty() {
        return Err(Unanswered::Failed(format!(
            "{what} has a {}-byte body: expected none",
            body.len()
        )));
    }
    Ok(message)
}
