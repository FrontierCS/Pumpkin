//! A session is one connection, which lasts as long as its sandbox. A reply names its request's
//! stream, a number the gateway uses once, and a sandbox has at most one op in flight.

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use std::{fmt, slice};

use op::{OpCall, OpReply};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decoder::Decoder;
pub use crate::ir::RelativePath;
use crate::ir::{AbsolutePath, Argv, CompanionName, Env, GpuModel, MAX_LABEL_BYTES, Mode};
use crate::{frame, hex};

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

// Covers 3 TCP retransmissions (1 s + 2 s + 4 s + 8 s) for an immediate peer message.
pub const PRESENTATION_TIMEOUT: Duration = Duration::from_secs(15);

pub fn read_hello(reader: &mut impl Read) -> io::Result<Option<Hello>> {
    let hello = Decoder::named(MAX_HELLO_BYTES, 0, ["the hello", "a hello"]);
    Ok(hello.read_one(reader)?.map(|(hello, _)| hello))
}

#[derive(Clone, Copy, Debug)]
pub enum Presented<'a> {
    Attestation(&'a Attestation),
    Grant(&'a RegistrationGrant),
}

pub fn write_presentation(writer: &mut impl Write, presented: Presented<'_>) -> io::Result<()> {
    let body = match presented {
        Presented::Attestation(attestation) => attestation.bytes(),
        Presented::Grant(grant) => grant.bytes(),
    };
    frame::write(writer, &PresentationJson {}, body)
}

pub fn read_attestation(reader: &mut impl Read) -> io::Result<Option<Attestation>> {
    let read = presentation(MAX_ATTESTATION_BYTES).read_one::<Presentation>(reader)?;
    read.map(|(_, bytes)| Attestation::try_from(bytes))
        .transpose()
        .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))
}

pub fn read_grant(reader: &mut impl Read) -> io::Result<Option<RegistrationGrant>> {
    let Some((Presentation, bytes)) = presentation(REGISTRATION_GRANT_BYTES).read_one(reader)?
    else {
        return Ok(None);
    };
    let Ok(bytes) = <[u8; REGISTRATION_GRANT_BYTES]>::try_from(bytes.as_slice()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the registration grant has the wrong length: expected the sandbox's",
        ));
    };
    Ok(Some(RegistrationGrant::from(bytes)))
}

fn presentation(max_presented: usize) -> Decoder {
    let names = ["the presentation", "a presentation"];
    Decoder::named(MAX_HELLO_BYTES, max_presented, names)
}

pub fn read_admission(reader: &mut impl Read) -> io::Result<Option<Admission>> {
    let names = ["the answer to the presentation", "an answer"];
    let decoder = Decoder::named(frame::MAX_MESSAGE_BYTES, 0, names);
    Ok(decoder.read_one(reader)?.map(|(answer, _)| answer))
}

// From a `Value`, whose errors omit byte positions, unlike a reader's.
#[derive(Deserialize)]
#[serde(try_from = "Value")]
struct Presentation;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresentationJson {}

impl TryFrom<Value> for Presentation {
    type Error = String;

    fn try_from(json: Value) -> Result<Self, Self::Error> {
        let PresentationJson {} = PresentationJson::deserialize(json).map_err(|error| {
            format!(
                "the presentation isn't of the sandbox protocol's form: {error}: both ends must be \
                 of one `pumpkin` build"
            )
        })?;
        Ok(Self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Admission {
    Admitted,
    Refused { message: String },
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

#[derive(Clone)]
pub struct Attestation(Vec<u8>);

// An EC2 instance's identity document and its signature take under 1 KiB as JSON; four times that
// leaves room for the fields that AWS adds to the document.
const MAX_ATTESTATION_BYTES: usize = 4096;

impl TryFrom<Vec<u8>> for Attestation {
    type Error = String;

    fn try_from(bytes: Vec<u8>) -> Result<Self, Self::Error> {
        if bytes.is_empty() || bytes.len() > MAX_ATTESTATION_BYTES {
            return Err(format!(
                "the attestation is {} bytes: expected 1 to {MAX_ATTESTATION_BYTES}",
                bytes.len()
            ));
        }
        Ok(Self(bytes))
    }
}

impl Attestation {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Attestation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Attestation(..)")
    }
}

/// Uses constant-time `==`, redacted `Debug`, no `Display`, and never quotes input on parse error.
#[derive(Clone)]
pub struct RegistrationGrant([u8; REGISTRATION_GRANT_BYTES]);

pub const REGISTRATION_GRANT_BYTES: usize = 16;

impl From<[u8; REGISTRATION_GRANT_BYTES]> for RegistrationGrant {
    fn from(bytes: [u8; REGISTRATION_GRANT_BYTES]) -> Self {
        Self(bytes)
    }
}

fn unhex(digits: &str) -> Option<Vec<u8>> {
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let (pairs, []) = digits.as_bytes().as_chunks() else {
        return None;
    };
    (pairs.iter())
        .map(|&[high, low]| Some((value(high)? << 4) | value(low)?))
        .collect()
}

impl TryFrom<String> for RegistrationGrant {
    type Error = String;

    fn try_from(digits: String) -> Result<Self, Self::Error> {
        // The error quotes none of the digits, which may be a grant's.
        let refused = || {
            format!(
                "the registration grant isn't {} lowercase hexadecimal digits: present the one \
                 the gateway issued for the sandbox",
                2 * REGISTRATION_GRANT_BYTES
            )
        };
        let bytes = unhex(&digits).and_then(|bytes| bytes.try_into().ok());
        bytes.map(Self).ok_or_else(refused)
    }
}

impl RegistrationGrant {
    pub fn digits(&self) -> String {
        hex(&self.0)
    }

    fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for RegistrationGrant {
    fn eq(&self, other: &Self) -> bool {
        // Accumulate differences across the entire grant.
        let differ = (self.0.iter().zip(&other.0)).fold(0, |differ, (a, b)| differ | (a ^ b));
        core::hint::black_box(differ) == 0
    }
}

impl Eq for RegistrationGrant {}

impl fmt::Debug for RegistrationGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RegistrationGrant(..)")
    }
}

/// Expose `dir` to this sandbox alone (the first connection identifies it; traverse permission
/// suffices).
#[derive(Debug)]
pub struct SocketDial {
    pub dir: PathBuf,
}

/// Must be on a private network (cleartext) with no role code running before `sandboxd`.
#[derive(Debug)]
pub struct PrivateDial {
    pub gateway: SocketAddr,
}

#[derive(Debug)]
pub struct Listening {
    pub grant: RegistrationGrant,
}

#[derive(Debug)]
pub struct Relayed {
    pub grant: RegistrationGrant,
    pub identity: TlsIdentity,
}

pub struct TlsIdentity {
    certificate: Vec<u8>,
    key: Vec<u8>,
}

impl TlsIdentity {
    pub fn new(certificate: Vec<u8>, key: Vec<u8>) -> Self {
        Self { certificate, key }
    }

    pub fn from_digits(certificate: &str, key: &str) -> Result<Self, String> {
        let bytes = |digits: &str, variable: &str| {
            unhex(digits).ok_or_else(|| {
                format!(
                    "{variable} isn't an even number of lowercase hexadecimal digits: set it to \
                     the digits of the identity issued for the companion"
                )
            })
        };
        Ok(Self {
            certificate: bytes(certificate, SANDBOXD_TLS_CERTIFICATE)?,
            key: bytes(key, SANDBOXD_TLS_KEY)?,
        })
    }

    pub fn certificate(&self) -> &[u8] {
        &self.certificate
    }

    pub fn key(&self) -> &[u8] {
        &self.key
    }

    pub fn certificate_digits(&self) -> String {
        hex(&self.certificate)
    }

    pub fn key_digits(&self) -> String {
        hex(&self.key)
    }
}

impl fmt::Debug for TlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Neither, so that no message or log carries the key by accident.
        f.write_str("TlsIdentity(..)")
    }
}

// One port for every container, as each container of a sandbox has an address of its own. IANA's
// registry assigns none of 7432 to 7436, so no registered service claims it:
// https://www.iana.org/assignments/service-names-port-numbers
pub const LISTEN_PORT: u16 = 7434;

const MAX_ROUTE_BYTES: usize = MAX_LABEL_BYTES + 1;

/// A relay answers nothing of its own: it carries what follows to the companion and back, or
/// closes the connection.
pub fn route(companion: &CompanionName) -> String {
    format!("{companion}\n")
}

pub fn read_route(reader: &mut impl Read) -> io::Result<CompanionName> {
    let expected = "expected a companion's name and a line feed";
    let mut name = Vec::with_capacity(MAX_ROUTE_BYTES);
    while name.len() < MAX_ROUTE_BYTES {
        // A byte at a time, so that none of what follows the route is taken from the connection.
        let mut byte = 0;
        let read = reader.read_exact(slice::from_mut(&mut byte));
        read.map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the connection ended before its route's line feed: {expected}"),
            ),
            _ => error,
        })?;
        if byte == b'\n' {
            // Bytes that aren't UTF-8 read as characters that no name holds.
            let name = String::from_utf8_lossy_owned(name);
            return CompanionName::try_from(name).map_err(|error| {
                let message = format!("the route names no companion: {error}");
                io::Error::new(io::ErrorKind::InvalidData, message)
            });
        }
        name.push(byte);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the route has no line feed in its first {MAX_ROUTE_BYTES} bytes: {expected}"),
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    host: String,
    port: u16,
}

impl Endpoint {
    pub fn new(host: String, port: u16) -> Result<Self, String> {
        let label = |label: &str| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        };
        // A last label of digits alone would make an IPv4 address of the name, which no certificate
        // for a name is.
        let numeric = host
            .rsplit('.')
            .next()
            .is_some_and(|last| last.bytes().all(|byte| byte.is_ascii_digit()));
        if host.len() > 253 || !host.split('.').all(label) || numeric {
            return Err(format!(
                "`{}` is not a DNS name: give the name the endpoint's certificate is for, such \
                 as `ta-1.w.modal.host`",
                host.escape_debug()
            ));
        }
        if port == 0 {
            return Err(format!(
                "port 0 of `{host}` is no endpoint's: give the port it serves"
            ));
        }
        Ok(Self { host, port })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

pub const SOCKET_NAME: &str = "s";

pub const SANDBOXD_GRANT: &str = "SANDBOXD_GRANT";

pub const SANDBOXD_TLS_CERTIFICATE: &str = "SANDBOXD_TLS_CERTIFICATE";

pub const SANDBOXD_TLS_KEY: &str = "SANDBOXD_TLS_KEY";

pub const SANDBOXD_ATTESTATION: &str = "SANDBOXD_ATTESTATION";

// Passed via env (not argv, which is world-readable via /proc); safe because sandboxd becomes
// non-dumpable and runs no role code before opening the session (which spends these secrets).
pub const SANDBOXD_GIVEN: [&str; 4] = [
    SANDBOXD_ATTESTATION,
    SANDBOXD_GRANT,
    SANDBOXD_TLS_CERTIFICATE,
    SANDBOXD_TLS_KEY,
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToSandbox {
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
    /// such as Modal's `dumb-init`, runs on. `sandboxd` replies once they are gone.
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
