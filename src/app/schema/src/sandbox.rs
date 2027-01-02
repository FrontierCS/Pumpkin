//! A session is one connection, which lasts as long as its sandbox. A reply names its request's
//! stream, a number the gateway uses once, and a sandbox has at most one op in flight.

use std::io::{self, Read};
use std::path::PathBuf;
use std::time::Duration;

use op::{OpCall, OpReply};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decoder::Decoder;
pub use crate::ir::RelativePath;
use crate::ir::{AbsolutePath, Argv, Env, GpuModel, Mode};

pub mod op;
pub mod tree;

pub const MAX_TRANSFER_BYTES: u64 = PUMPKIN_BYTES;

pub const MAX_OP_PAYLOAD_BYTES: u64 = 64 << 20;

// A lead agent and six helpers, each waiting on one response at a time.
pub const MAX_MODEL_REQUESTS_IN_FLIGHT: usize = 7;

// As many as an op's payload, since the gateway holds each whole, as it holds a payload.
pub const MAX_MODEL_REQUEST_BYTES: u64 = MAX_OP_PAYLOAD_BYTES;

const PUMPKIN: AbsolutePath = AbsolutePath::from_static("/pumpkin");
const INPUT: RelativePath = RelativePath::from_static("in");
const OUTPUT: RelativePath = RelativePath::from_static("out");
const HOME: RelativePath = RelativePath::from_static("home");
const LOG: RelativePath = RelativePath::from_static("log");

pub fn pumpkin_dir() -> AbsolutePath {
    PUMPKIN
}

pub fn pumpkin_subdirs() -> [RelativePath; 4] {
    [INPUT, OUTPUT, HOME, LOG]
}

pub fn dir_mode() -> Mode {
    Mode::new(0o755)
}

pub fn file_mode() -> Mode {
    Mode::new(0o644)
}

pub fn out_dir() -> RelativePath {
    OUTPUT
}

pub fn log_dir() -> RelativePath {
    LOG
}

// The host collects the file, then reads it whole into memory for the body, which may parse it
// as a document: the bound keeps what the host holds for it small, and a document cut short is no
// document. A return is held whole in a line of the run's log and in a reply or `outcome.json`.
// 1 MiB holds a result that a body returns fields of with room to spare.
pub const RESULT_MAX_BYTES: u64 = 1 << 20;

pub fn command_env(env: &Env) -> Env {
    crate::env::with_home(env, &PUMPKIN.join(&HOME))
}

pub fn command_stdout() -> RelativePath {
    LOG.join(&const { RelativePath::from_static("command.stdout") })
}

pub fn command_stderr() -> RelativePath {
    LOG.join(&const { RelativePath::from_static("command.stderr") })
}

pub fn command_stdin() -> RelativePath {
    INPUT.join(&const { RelativePath::from_static("command.stdin") })
}

/// A provider may back it with the role's memory, so that its files and the role's processes share
/// the role's memory limit: a role can keep there at most the smaller of the two.
pub const PUMPKIN_BYTES: u64 = 1 << 30;

pub const SANDBOXD_PATH: &str = "/.pumpkin/sandboxd";

pub const SANDBOXCTL_PATH: &str = "/.pumpkin/bin/sandboxctl";

pub const CONTROL_SOCKET: &str = "/pumpkin/sandboxctl/socket";

pub const MODEL_PORT: u16 = 11235;

/// Not `localhost`, which may also name the IPv6 loopback, where nothing listens.
pub fn model_url() -> String {
    format!("http://127.0.0.1:{MODEL_PORT}")
}

// Room for the names of 8 GPUs, the most that any provider gives one sandbox, each of fewer than
// the 96 bytes that `nvidia-smi` names a device in, quoted and followed by a comma, beside the rest
// of the hello, which takes under 128.
pub const MAX_HELLO_BYTES: usize = 1024;
const _: () = assert!(8 * (96 + 3) + 128 <= MAX_HELLO_BYTES);

pub fn read_hello(reader: &mut impl Read) -> io::Result<Option<Hello>> {
    let hello = Decoder::named(MAX_HELLO_BYTES, 0, ["the hello", "a hello"]);
    Ok(hello.read_one(reader)?.map(|(hello, _)| hello))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(into = "HelloJson", try_from = "Value")]
pub struct Hello {
    /// The GPUs that `sandboxd` saw as it started, each by its model as `nvidia-smi` names it; none
    /// where it couldn't tell, as in a sandbox without a GPU, or where their names would make the
    /// hello longer than [`MAX_HELLO_BYTES`].
    pub gpus: Option<Vec<GpuModel>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HelloJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    gpus: Option<Vec<GpuModel>>,
}

impl From<Hello> for HelloJson {
    fn from(Hello { gpus }: Hello) -> Self {
        Self { gpus }
    }
}

impl TryFrom<Value> for Hello {
    type Error = String;

    fn try_from(json: Value) -> Result<Self, Self::Error> {
        let HelloJson { gpus } = HelloJson::deserialize(json).map_err(|error| {
            format!(
                "the hello isn't of the sandbox protocol's form: {error}: open the session as \
                 a sandboxd of this build does"
            )
        })?;
        Ok(Self { gpus })
    }
}

/// Expose `dir` to this sandbox alone (the first connection identifies it; traverse permission
/// suffices).
#[derive(Debug)]
pub struct SocketDial {
    pub dir: PathBuf,
}

pub const SOCKET_NAME: &str = "s";

/// A network may forget a connection that says nothing, and tell neither end.
pub const ALIVE_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToSandbox {
    /// Sent every [`ALIVE_EVERY`], so that `sandboxd` can tell a dead connection from a quiet one.
    Alive,
    /// `sandboxd` replies once: when the tree has been written, or at the first failure.
    Put {
        stream: u32,
        dir: AbsolutePath,
        root: Root,
    },
    Entry {
        stream: u32,
        entry: Entry,
    },
    Data {
        stream: u32,
    },
    End {
        stream: u32,
    },
    Start {
        stream: u32,
        launch: Launch,
    },
    /// Kills the process group of the command started on stream `command`, if the command still
    /// runs, and replies once it has signalled it; the command's exit follows on its own stream. A
    /// process that left the group runs on until a freeze.
    Kill {
        stream: u32,
        command: u32,
    },
    /// Kills every process that the role's user runs in the sandbox but `sandboxd`, which is every
    /// process but `sandboxd` where `sandboxd` is the sandbox's first process, and refuses to start
    /// more, so that what is collected afterwards can't change. A platform's own first process,
    /// such as an init, runs on. `sandboxd` replies once they are gone.
    Freeze {
        stream: u32,
    },
    /// A regular file at `path` is sent as the tree of that one file, by its name.
    Collect {
        stream: u32,
        path: AbsolutePath,
    },
    OpReply {
        op: u32,
        reply: OpReply,
    },
    ModelResponse {
        request: u32,
        status: u16,
        headers: Vec<(String, String)>,
    },
    ModelData {
        request: u32,
    },
    /// The end of the response to model request `request`, which takes the request out of flight:
    /// whole, or `cut` short, which its client must not take as whole. With no `ModelResponse`
    /// before it, the request ends without a response, cut short.
    ModelEnd {
        request: u32,
        cut: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FromSandbox {
    /// As [`ToSandbox::Alive`].
    Alive,
    Done {
        stream: u32,
    },
    /// The request on `stream` failed, and nothing more follows on it.
    Failed {
        stream: u32,
        message: String,
    },
    /// The command started on `stream` exited. Other processes in its group may live on.
    Exited {
        stream: u32,
        status: ExitStatus,
    },
    Entry {
        stream: u32,
        entry: Entry,
    },
    Data {
        stream: u32,
    },
    End {
        stream: u32,
    },
    /// Opens op `op`, while no other op is in flight. Its payload, of `size` bytes, at most
    /// [`MAX_OP_PAYLOAD_BYTES`], follows in `OpData` frames. Only a call that takes one
    /// ([`OpCall::takes_payload`]) has one; `size` is 0 for any other. The op is whole once `size`
    /// bytes of `OpData` have arrived, at once for 0, and the gateway answers it after that.
    Op {
        op: u32,
        call: OpCall,
        size: u64,
    },
    OpData {
        op: u32,
    },
    /// Opens model request `request` for a client of the model endpoint that `sandboxd` serves for
    /// a role with a model route: an HTTP request with the method, path and headers the client
    /// sent, the headers' names in lowercase. Its number is none that a model request in flight
    /// has, in a number space apart from ops', and it is in flight from here to its response's
    /// [`ToSandbox::ModelEnd`]: at most [`MAX_MODEL_REQUESTS_IN_FLIGHT`] are. Its body, of `size`
    /// bytes, at most [`MAX_MODEL_REQUEST_BYTES`], follows in `ModelData` frames, as an op's
    /// payload does, and the gateway responds once all of it has arrived, at once for 0.
    ModelRequest {
        request: u32,
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        size: u64,
    },
    ModelData {
        request: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub argv: Argv,
    /// Variables set over the environment `sandboxd` itself was given.
    pub env: Env,
    pub cwd: AbsolutePath,
    pub stdin: Option<AbsolutePath>,
    pub stdout: AbsolutePath,
    pub stderr: AbsolutePath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Root {
    Kept,
    New,
    Replaced,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Entry {
    Dir {
        path: RelativePath,
        mode: Mode,
    },
    File {
        path: RelativePath,
        size: u64,
        mode: Mode,
    },
}

// Read, write and execute, for its owner, its group and others, mean the same where the receiving
// side's user owns the entry, as it owns all it writes. Ownership, and the set-user-ID,
// set-group-ID and sticky bits, which a sender could plant to its receiver's harm, never cross.
pub fn tree_mode(st_mode: u32) -> Mode {
    Mode::new((st_mode & 0o777) as u16)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ExitStatus {
    /// It exited with this status.
    Code(i32),
    /// This signal killed it.
    Signal(i32),
}
