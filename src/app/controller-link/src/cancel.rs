//! A cancellation may report that the driver was signalled before the final answer or refusal.

use std::io::{self, Read, Write};

use schema::frame;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::stream::{self, Unanswered};

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Head {
    Stopping,
    Ended { body_bytes: u64 },
    EndedUnreaped { message: String },
    Unstarted,
    Stopped { writer: Option<String> },
}

/// The final answer, whose `reaped` is the report of what the run left, which can span several
/// frames.
pub enum Answer<R> {
    Ended { reaped: R },
    EndedUnreaped { message: String },
    Unstarted,
    Stopped { writer: Option<String> },
}

pub fn stopping(output: &mut impl Write) -> io::Result<()> {
    frame::write(output, &Head::Stopping, &[])
}

pub fn write<R: Serialize>(
    output: &mut impl Write,
    answer: Result<Answer<R>, String>,
) -> io::Result<()> {
    let head = match answer {
        Ok(Answer::Ended { reaped }) => {
            return stream::json::write(output, |body_bytes| Head::Ended { body_bytes }, &reaped);
        }
        Ok(Answer::EndedUnreaped { message }) => Head::EndedUnreaped { message },
        Ok(Answer::Unstarted) => Head::Unstarted,
        Ok(Answer::Stopped { writer }) => Head::Stopped { writer },
        Err(message) => return stream::refuse(output, message),
    };
    frame::write(output, &head, &[])
}

pub fn read<R: DeserializeOwned>(
    input: &mut impl Read,
    mut stopping: impl FnMut(),
) -> Result<Result<Answer<R>, String>, Unanswered> {
    loop {
        let answer = match stream::item_head(input)? {
            Ok(Head::Stopping) => {
                stopping();
                continue;
            }
            Ok(Head::Ended { body_bytes }) => Answer::Ended {
                reaped: stream::json::read(input, body_bytes, "its reap of the run")?,
            },
            Ok(Head::EndedUnreaped { message }) => Answer::EndedUnreaped { message },
            Ok(Head::Unstarted) => Answer::Unstarted,
            Ok(Head::Stopped { writer }) => Answer::Stopped { writer },
            Err(message) => return Ok(Err(message)),
        };
        return Ok(Ok(answer));
    }
}
