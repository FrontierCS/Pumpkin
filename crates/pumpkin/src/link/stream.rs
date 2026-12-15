use std::io::{self, Read};

use schema::frame;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The head of an answer, or of a refusal.
#[derive(Serialize, Deserialize)]
// The whole of serde's message for a head that is neither, which would otherwise name this type.
#[serde(tag = "type", rename_all = "snake_case")]
#[serde(expecting = "it is neither an answer to the request nor a refusal")]
pub(super) enum Head<H> {
    /// Nothing took effect, or, in a streamed answer, nothing after the items before it, for the
    /// reason that `message` gives, with what to do.
    Refused { message: String },
    /// The answer's head, which carries its tag itself.
    #[serde(untagged)]
    Answered(H),
}

/// Why a link gave no answer.
#[derive(Debug)]
pub(crate) enum Unanswered {
    /// The frames ended before what was asked for was whole, as when the connection is cut: how.
    /// A repeatable request may be asked again over another link.
    Unreached(String),
    /// `ssh` didn't run, or what arrived is no frame that `serve` sends, which asking again would
    /// meet again: why.
    Failed(String),
}

/// The next frame of a streamed answer, or the peer's refusal at that point.
pub(super) fn item<H: DeserializeOwned>(
    input: &mut impl Read,
) -> Result<Result<(H, Vec<u8>), String>, Unanswered> {
    let (head, body) = read(input, "the answer")?;
    match head {
        Head::Answered(item) => Ok(Ok((item, body))),
        Head::Refused { message } if body.is_empty() => Ok(Err(message)),
        Head::Refused { .. } => Err(Unanswered::Failed("a refusal has a body".to_owned())),
    }
}

pub(super) fn read<T: DeserializeOwned>(
    input: &mut impl Read,
    what: &str,
) -> Result<(T, Vec<u8>), Unanswered> {
    match frame::read(input) {
        Ok(Some(read)) => Ok(read),
        Ok(None) => Err(Unanswered::Unreached(format!("ended before {what}"))),
        Err(error) => Err(match error.kind() {
            io::ErrorKind::UnexpectedEof => Unanswered::Unreached(format!("ended within {what}")),
            io::ErrorKind::InvalidData => Unanswered::Failed(format!(
                "{what} is no frame that `pumpkin controller serve` sends: {error}: expected \
                 its frames alone on the standard output there, which a shell's startup file \
                 may write to"
            )),
            _ => Unanswered::Failed(format!("reading {what} from `ssh` failed: {error}")),
        }),
    }
}
