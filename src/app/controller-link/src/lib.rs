//! The frames of controller answers and of the follow, cancellation and record copy streams, and
//! the client's retries.

use std::io::{self, Read};

use schema::frame;
use serde::de::DeserializeOwned;
use stream::Unanswered;

pub mod cancel;
pub mod follow;
pub mod record;
pub mod retry;
pub mod stream;

// The client can fetch a recorded model request in one answer.
const MAX_ANSWER_BODY_BYTES: u64 = 256 * 1024 * 1024;
const _: () = assert!(MAX_ANSWER_BODY_BYTES > schema::sandbox::MAX_MODEL_REQUEST_BYTES);

/// The next frame of a streamed answer, or the peer's refusal at that point.
fn item<H: DeserializeOwned>(
    input: &mut impl Read,
) -> Result<Result<(H, Vec<u8>), String>, Unanswered> {
    let (head, body) = read(input, "the answer")?;
    match head {
        stream::Head::Answered(item) => Ok(Ok((item, body))),
        stream::Head::Refused { message } if body.is_empty() => Ok(Err(message)),
        stream::Head::Refused { .. } => Err(Unanswered::Failed("a refusal has a body".to_owned())),
    }
}

fn read<T: DeserializeOwned>(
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
