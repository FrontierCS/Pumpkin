//! Following a job across links. Only whole frames advance the log offset, and milestones that
//! the next link reads again from the run's record are shown once.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::time::Duration;

use schema::frame;
use serde::{Deserialize, Serialize};

use super::stream::{self, Unanswered};

const FIRST_FOLLOW_POLL: Duration = Duration::from_millis(10);
pub const LAST_FOLLOW_POLL: Duration = Duration::from_secs(1);

/// Poll soon after activity and back off when the log stays quiet.
pub struct Polls(Duration);

impl Default for Polls {
    fn default() -> Self {
        Self(FIRST_FOLLOW_POLL)
    }
}

impl Polls {
    pub fn pause(&mut self) -> Duration {
        let pause = self.0;
        self.0 = (pause * 2).min(LAST_FOLLOW_POLL);
        pause
    }

    pub const fn restart(&mut self) {
        self.0 = FIRST_FOLLOW_POLL;
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Followed {
    Logged,
    Said { body_bytes: u64 },
    Ran { writer: Option<String> },
    Unstarted,
}

pub enum Message<'a> {
    Logged(&'a [u8]),
    Said(&'a str),
    Ran { writer: Option<String> },
    Unstarted,
}

pub fn write(output: &mut impl Write, message: Message<'_>) -> io::Result<()> {
    match message {
        Message::Logged([]) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a logged frame needs bytes",
        )),
        Message::Logged(bytes) => frame::write(output, &Followed::Logged, bytes),
        Message::Said(message) => {
            let body_bytes = message.len() as u64;
            if body_bytes > stream::MAX_ANSWER_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "milestone exceeds the answer size limit",
                ));
            }
            let head = Followed::Said { body_bytes };
            frame::write(output, &head, &[])?;
            stream::write_parts(output, message.as_bytes())
        }
        Message::Ran { writer } => frame::write(output, &Followed::Ran { writer }, &[]),
        Message::Unstarted => frame::write(output, &Followed::Unstarted, &[]),
    }
}

#[derive(Default)]
pub struct Follower {
    log_bytes: u64,
    asked: bool,
    said: BTreeSet<String>,
}

pub enum Output<'a> {
    Logged(&'a [u8]),
    EndLine,
    Said(&'a str),
}

pub enum Finished {
    Ran { writer: Option<String> },
    Unstarted,
}

impl Follower {
    /// Ask from the first log byte not yet shown. Only a request sent whole counts for replay.
    pub fn request<T>(
        &mut self,
        send: impl FnOnce(u64, bool) -> Result<T, Unanswered>,
    ) -> Result<T, Unanswered> {
        send(self.log_bytes, self.asked).inspect(|_| self.asked = true)
    }

    /// Read one message, including all parts of a milestone. A refusal ends the stream.
    pub fn read(
        &mut self,
        input: &mut impl Read,
        mut show: impl FnMut(Output<'_>),
        progress: &mut dyn FnMut(),
    ) -> Result<ControlFlow<Result<Finished, String>>, Unanswered> {
        use Unanswered::Failed;
        let (item, body) = match stream::item::<Followed>(input)? {
            Ok(frame) => frame,
            Err(message) => return Ok(ControlFlow::Break(Err(message))),
        };
        if !matches!(item, Followed::Logged) {
            show(Output::EndLine);
            if !body.is_empty() {
                return Err(Failed(
                    "a follow frame other than logged has a body".to_owned(),
                ));
            }
        }
        let finished = match item {
            Followed::Logged => {
                if body.is_empty() {
                    return Err(Failed("a logged frame has no bytes".to_owned()));
                }
                show(Output::Logged(&body));
                self.log_bytes += body.len() as u64;
                progress();
                return Ok(ControlFlow::Continue(()));
            }
            Followed::Said { body_bytes } => {
                let bytes = stream::body(input, body_bytes)?;
                let message = String::from_utf8(bytes)
                    .map_err(|error| Failed(format!("its milestone isn't UTF-8: {error}")))?;
                if !self.said.contains(&message) {
                    show(Output::Said(&message));
                    self.said.insert(message);
                    progress();
                }
                return Ok(ControlFlow::Continue(()));
            }
            Followed::Ran { writer } => Finished::Ran { writer },
            Followed::Unstarted => Finished::Unstarted,
        };
        Ok(ControlFlow::Break(Ok(finished)))
    }
}
