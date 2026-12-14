use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::num::NonZeroU64;

use lang::{Args, Label};
use schema::ir::{AbsolutePath, ArgumentValue, Argv, Container, Name};
use schema::sandbox::op::RunnerOutput;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Serialize, Deserialize)]
pub struct Invocation<'a> {
    pub args: Cow<'a, Args>,
    pub file: Label,
    pub function: Name,
    pub keywords: Cow<'a, Map<String, Value>>,
    pub context: Context<'a>,
}

#[derive(Serialize, Deserialize)]
pub enum Context<'a> {
    Job {
        caller: String,
        arguments: Cow<'a, BTreeMap<Name, ArgumentValue>>,
    },
    Final {
        submissions: Cow<'a, [(Name, Option<usize>)]>,
    },
}

pub(super) type Output = Result<Vec<(Name, Value)>, String>;

#[derive(Serialize, Deserialize)]
pub(super) enum Message {
    Source(Label),
    Target(Request),
    Finished(Output),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    RunnerOpen {
        grant: Name,
    },
    RunnerPut {
        grant: Name,
        lease: u64,
        container: Container,
        tree: AbsolutePath,
        to: AbsolutePath,
    },
    RunnerGet {
        grant: Name,
        lease: u64,
        container: Container,
        from: AbsolutePath,
        to: AbsolutePath,
    },
    RunnerRun {
        grant: Name,
        lease: u64,
        container: Container,
        argv: Argv,
        timeout_seconds: Option<NonZeroU64>,
    },
    RunnerClose {
        grant: Name,
        lease: u64,
    },
    Put {
        path: AbsolutePath,
        input_slot: usize,
    },
    Run {
        argv: Argv,
    },
    Capture {
        argv: Argv,
        stdin: Option<usize>,
    },
    Get {
        path: AbsolutePath,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    Done,
    Lease(u64),
    Output(RunnerOutput),
    Text(String),
}

// Leave room for both copies, the interpreter and its values in a bounded guest.
pub const MESSAGE_BYTES: usize = 64 << 20;

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    write(&mut bytes, value, MESSAGE_BYTES)?;
    Ok(bytes)
}

pub(super) fn write(sink: impl Write, value: &impl Serialize, left: usize) -> Result<(), String> {
    serde_json::to_writer(Limited { sink, left }, value).map_err(|error| error.to_string())
}

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    if bytes.len() > MESSAGE_BYTES {
        return Err("worker message exceeds its byte limit".into());
    }
    serde_json::from_slice(bytes).map_err(|error| error.to_string())
}

struct Limited<W> {
    sink: W,
    left: usize,
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.left {
            return Err(io::Error::other("worker message exceeds its byte limit"));
        }
        let written = self.sink.write(bytes)?;
        self.left -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}
