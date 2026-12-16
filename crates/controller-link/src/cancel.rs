//! A cancellation may report that the driver was signalled before the final answer or refusal.

use std::io::{self, Read, Write};

use schema::frame;
use schema::ir::Name;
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

/// The final answer. The report of what the run left can span several frames.
pub enum Answer {
    Ended { reaped: RunReaped },
    EndedUnreaped { message: String },
    Unstarted,
    Stopped { writer: Option<String> },
}

#[derive(Serialize, Deserialize)]
pub struct RunReaped {
    pub id: String,
    pub record: String,
    pub unreached: Vec<(Name, String)>,
    pub sandboxes: Vec<(Name, Vec<String>)>,
    pub sockets: Option<String>,
    pub lost: bool,
    pub failed: Option<String>,
}

impl RunReaped {
    pub fn left(&self) -> bool {
        !self.sandboxes.is_empty() || self.sockets.is_some() || self.lost
    }

    pub fn reached(&self) -> bool {
        self.unreached.is_empty()
    }
}

pub fn stopping(output: &mut impl Write) -> io::Result<()> {
    frame::write(output, &Head::Stopping, &[])
}

pub fn write(output: &mut impl Write, answer: Result<Answer, String>) -> io::Result<()> {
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

pub fn read(
    input: &mut impl Read,
    mut stopping: impl FnMut(),
) -> Result<Result<Answer, String>, Unanswered> {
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
