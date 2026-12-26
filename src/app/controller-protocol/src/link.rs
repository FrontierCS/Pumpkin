pub mod copy;
mod health;
pub mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::time::SystemTime;

use config::ClientPartKind;
use controller_link::cancel;
use controller_link::stream::{self, Head, Unanswered, write_parts};
use members::Member;
use progress::{Listing, Unlisted};
use provider::RunTag;
use reap::{Reaping, RunReaped};
use schema::frame;
use schema::ir::Sha256Digest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use view::{ContentType, Status, Viewed};

pub use self::health::{Health, HealthDisks, HealthDrain, HealthRequest};

pub const USER: &str = "pumpkin";

pub const MAX_REQUEST_BODY_BYTES: usize = 16 << 20;

pub type CancelAnswer = cancel::Answer<RunReaped>;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Hello {
    Serving,
    Absent,
}

pub trait Request {
    type Answer;
    type Head: Serialize + DeserializeOwned;

    fn ask(self) -> Ask;

    fn sent(answer: Self::Answer) -> io::Result<(Self::Head, Vec<u8>)>;

    fn received(head: Self::Head, input: &mut impl Read) -> Result<Self::Answer, Unanswered>;
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Ask {
    Copy(copy::CopyRequest),
    Copied(copy::CopiedRequest),
    Follow {
        id: RunTag,
        log_from_bytes: u64,
        after_cut: bool,
    },
    Health(HealthRequest),
    Jobs(JobsRequest),
    List(ListRequest),
    View(ViewRequest),
    Start(StartRequest),
    Cancel(CancelRequest),
    Reap(ReapRequest),
    Lacks(store::Lacks),
    Put(store::Put),
    Puts {
        blobs: Vec<store::Put>,
    },
}

impl Ask {
    pub fn buffered_bytes(&self) -> io::Result<usize> {
        let bytes = match self {
            Self::Copy(copy) => copy.held_bytes,
            Self::Start(start) => start.body_bytes,
            Self::Cancel(CancelRequest {
                credential_bytes, ..
            })
            | Self::Reap(ReapRequest { credential_bytes }) => (credential_bytes.values())
                .fold(0, |total: usize, bytes| total.saturating_add(*bytes)),
            Self::Lacks(request) => request.body_bytes,
            _ => 0,
        };
        if bytes > MAX_REQUEST_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a request's body holds at most 16 MiB",
            ));
        }
        Ok(bytes)
    }
}

#[derive(Serialize, Deserialize)]
pub struct ListRequest {
    pub prefixes: Vec<String>,
    pub all: bool,
    pub controller: config::controller::Name,
    pub config: Option<String>,
    pub program: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListedHead {
    Listed { body_bytes: u64 },
}

impl Request for ListRequest {
    type Answer = Listed;
    type Head = ListedHead;

    fn ask(self) -> Ask {
        Ask::List(self)
    }

    fn sent(listed: Listed) -> io::Result<(ListedHead, Vec<u8>)> {
        let body = serde_json::to_vec(&listed)?;
        let body_bytes = body.len() as u64;
        Ok((ListedHead::Listed { body_bytes }, body))
    }

    fn received(head: ListedHead, input: &mut impl Read) -> Result<Listed, Unanswered> {
        let ListedHead::Listed { body_bytes } = head;
        stream::json::read(input, body_bytes, "its listing")
    }
}

#[derive(Serialize, Deserialize)]
pub struct Listed {
    pub listing: Listing,
    pub unlisted: Vec<Unlisted>,
}

#[derive(Serialize, Deserialize)]
pub struct JobsRequest {}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobsHead {
    Jobs { body_bytes: u64 },
}

#[derive(Serialize, Deserialize)]
pub struct Jobs {
    pub member: Member,
    pub jobs: Vec<Job>,
}

#[derive(Serialize, Deserialize)]
pub struct Job {
    pub id: RunTag,
    pub owner: Owner,
}

pub fn started(id: &str) -> Option<SystemTime> {
    runtime::minted(id).and_then(|since| SystemTime::UNIX_EPOCH.checked_add(since))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Owner {
    Member { member: Member },
    Unread { error: String },
}

impl From<Result<Member, String>> for Owner {
    fn from(member: Result<Member, String>) -> Self {
        match member {
            Ok(member) => Self::Member { member },
            Err(error) => Self::Unread { error },
        }
    }
}

impl Request for JobsRequest {
    type Answer = Jobs;
    type Head = JobsHead;

    fn ask(self) -> Ask {
        Ask::Jobs(self)
    }

    fn sent(jobs: Jobs) -> io::Result<(JobsHead, Vec<u8>)> {
        let body = serde_json::to_vec(&jobs)?;
        let body_bytes = body.len() as u64;
        Ok((JobsHead::Jobs { body_bytes }, body))
    }

    fn received(head: JobsHead, input: &mut impl Read) -> Result<Jobs, Unanswered> {
        let JobsHead::Jobs { body_bytes } = head;
        serde_json::from_slice(&stream::read_body(input, body_bytes)?)
            .map_err(|error| Unanswered::Failed(format!("its jobs don't read: {error}")))
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct StartRequest {
    body_bytes: usize,
    secret_bytes: usize,
}

pub struct Secrets<'b> {
    pub keys: Vec<&'b [u8]>,
    pub credentials: BTreeMap<ClientPartKind, &'b [u8]>,
}

#[derive(Serialize, Deserialize)]
pub struct JobStart {
    pub id: RunTag,
    pub project: String,
    pub operator_args: Vec<String>,
    pub tree: Sha256Digest,
    pub install: Sha256Digest,
    pub words: Vec<String>,
    pub sent: config::Sent,
    pub key_bytes: Vec<usize>,
    pub credential_bytes: BTreeMap<ClientPartKind, usize>,
}

impl StartRequest {
    pub fn encode(start: &JobStart, body: &mut Vec<u8>) -> Result<Self, String> {
        let secret_bytes = body.len();
        serde_json::to_writer(&mut *body, start)
            .map_err(|error| format!("writing the job's start: {error}"))?;
        Ok(Self {
            body_bytes: body.len(),
            secret_bytes,
        })
    }

    pub fn decode(self, body: &[u8]) -> Result<(JobStart, Secrets<'_>), String> {
        let (secrets, job) = body
            .split_at_checked(self.secret_bytes)
            .ok_or("the job's keys and credentials exceed its request body")?;
        let start: JobStart = serde_json::from_slice(job)
            .map_err(|error| format!("reading the job's start: {error}"))?;
        let lengths = (start.key_bytes.iter()).chain(start.credential_bytes.values());
        let Some((mut keys, [])) = split(lengths.copied(), secrets) else {
            return Err("the job gives a different length for its keys and credentials".to_owned());
        };
        let brought: BTreeSet<ClientPartKind> = start.sent.parts.kinds().collect();
        let unbrought = (start.credential_bytes.keys()).find(|kind| !brought.contains(kind));
        if let Some(kind) = unbrought {
            return Err(format!(
                "the job sends credentials of `{}`, a kind of part of a provider's settings that it \
                 doesn't bring",
                kind.name()
            ));
        }
        let credentials = by_kind(
            &start.credential_bytes,
            keys.split_off(start.key_bytes.len()),
        );
        let secrets = Secrets { keys, credentials };
        Ok((start, secrets))
    }
}

pub fn append_credentials(
    credentials: BTreeMap<ClientPartKind, Vec<u8>>,
    body: &mut Vec<u8>,
) -> BTreeMap<ClientPartKind, usize> {
    let bytes = (credentials.iter())
        .map(|(kind, read)| (*kind, read.len()))
        .collect();
    body.extend(credentials.into_values().flatten());
    bytes
}

fn whole_credentials<'b>(
    credential_bytes: &BTreeMap<ClientPartKind, usize>,
    body: &'b [u8],
) -> Result<BTreeMap<ClientPartKind, &'b [u8]>, String> {
    match split(credential_bytes.values().copied(), body) {
        Some((credentials, [])) => Ok(by_kind(credential_bytes, credentials)),
        _ => Err("the request gives a different length for its credentials".to_owned()),
    }
}

fn by_kind<'b>(
    credential_bytes: &BTreeMap<ClientPartKind, usize>,
    credentials: Vec<&'b [u8]>,
) -> BTreeMap<ClientPartKind, &'b [u8]> {
    credential_bytes.keys().copied().zip(credentials).collect()
}

fn split(lengths: impl IntoIterator<Item = usize>, mut body: &[u8]) -> Option<(Vec<&[u8]>, &[u8])> {
    let mut parts = Vec::new();
    for bytes in lengths {
        let (part, rest) = body.split_at_checked(bytes)?;
        parts.push(part);
        body = rest;
    }
    Some((parts, body))
}

pub enum StartAnswer {
    Started { unrecorded: Option<String> },
    AlreadyStarted,
    Unconfirmed { message: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StartHead {
    Started { unrecorded: Option<String> },
    AlreadyStarted,
    Unconfirmed { message: String },
}

impl Request for StartRequest {
    type Answer = StartAnswer;
    type Head = StartHead;

    fn ask(self) -> Ask {
        Ask::Start(self)
    }

    fn sent(answer: StartAnswer) -> io::Result<(StartHead, Vec<u8>)> {
        Ok(match answer {
            StartAnswer::Started { unrecorded } => (StartHead::Started { unrecorded }, Vec::new()),
            StartAnswer::AlreadyStarted => (StartHead::AlreadyStarted, Vec::new()),
            StartAnswer::Unconfirmed { message } => {
                (StartHead::Unconfirmed { message }, Vec::new())
            }
        })
    }

    fn received(head: StartHead, _: &mut impl Read) -> Result<StartAnswer, Unanswered> {
        match head {
            StartHead::Started { unrecorded } => Ok(StartAnswer::Started { unrecorded }),
            StartHead::AlreadyStarted => Ok(StartAnswer::AlreadyStarted),
            StartHead::Unconfirmed { message } => Ok(StartAnswer::Unconfirmed { message }),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CancelRequest {
    pub id: RunTag,
    pub any_member: bool,
    pub credential_bytes: BTreeMap<ClientPartKind, usize>,
}

impl CancelRequest {
    pub fn credentials<'b>(
        &self,
        body: &'b [u8],
    ) -> Result<BTreeMap<ClientPartKind, &'b [u8]>, String> {
        whole_credentials(&self.credential_bytes, body)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReapRequest {
    pub credential_bytes: BTreeMap<ClientPartKind, usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReapHead {
    Run { body_bytes: u64 },
    Reaped,
}

impl ReapRequest {
    pub fn credentials<'b>(
        &self,
        body: &'b [u8],
    ) -> Result<BTreeMap<ClientPartKind, &'b [u8]>, String> {
        whole_credentials(&self.credential_bytes, body)
    }

    pub fn write_run(output: &mut impl Write, reaping: &Reaping) -> io::Result<()> {
        stream::json::write(output, |body_bytes| ReapHead::Run { body_bytes }, reaping)
    }

    pub fn read(
        input: &mut impl Read,
        mut reported: impl FnMut(Reaping) -> Result<(), String>,
    ) -> Result<Result<(), String>, Unanswered> {
        loop {
            match stream::item_head(input)? {
                Ok(ReapHead::Run { body_bytes }) => {
                    let reaping = stream::json::read(input, body_bytes, "its reap of a run")?;
                    if let Err(error) = reported(reaping) {
                        return Ok(Err(error));
                    }
                }
                Ok(ReapHead::Reaped) => return Ok(Ok(())),
                Err(message) => return Ok(Err(message)),
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ViewRequest {
    pub target: String,
    pub deflate: bool,
    pub controller: config::controller::Name,
    pub config: Option<String>,
    pub program: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewedHead {
    Viewed {
        status: String,
        content_type: String,
        deflated: bool,
        body_bytes: u64,
    },
}

impl Request for ViewRequest {
    type Answer = Viewed;
    type Head = ViewedHead;

    fn ask(self) -> Ask {
        Ask::View(self)
    }

    fn sent(viewed: Viewed) -> io::Result<(ViewedHead, Vec<u8>)> {
        let Viewed {
            status,
            content_type,
            deflated,
            body,
        } = viewed;
        let body_bytes = body.len() as u64;
        let head = ViewedHead::Viewed {
            status: status.text().to_owned(),
            content_type: content_type.text().to_owned(),
            deflated,
            body_bytes,
        };
        Ok((head, body))
    }

    fn received(head: ViewedHead, input: &mut impl Read) -> Result<Viewed, Unanswered> {
        let ViewedHead::Viewed {
            status,
            content_type,
            deflated,
            body_bytes,
        } = head;
        let unsent = |what: &str, text: &str, like: &str| {
            Unanswered::Failed(format!(
                "its view answered with the {what} `{}`, which no view of this build sends: \
                 expected one such as `{like}`",
                text.escape_debug()
            ))
        };
        let Some(status) = Status::parsed(&status) else {
            return Err(unsent("status", &status, Status::Ok.text()));
        };
        let Some(content_type) = ContentType::parsed(&content_type) else {
            return Err(unsent("type", &content_type, ContentType::Json.text()));
        };
        let body = stream::read_body(input, body_bytes)?;
        Ok(Viewed {
            status,
            content_type,
            deflated,
            body,
        })
    }
}

pub fn answer<R: Request>(
    output: &mut impl Write,
    request: R,
    answering: impl FnOnce(R) -> Result<R::Answer, String>,
) -> io::Result<()> {
    let (head, body) = match answering(request) {
        Ok(answer) => {
            let (head, body) = R::sent(answer)?;
            (Head::Answered(head), body)
        }
        Err(message) => (Head::Refused { message }, Vec::new()),
    };
    frame::write(output, &head, &[])?;
    write_parts(output, &body)
}

pub fn install(digest: &Sha256Digest) -> String {
    install_of(digest)
}

fn install_of(digest: &Sha256Digest) -> String {
    format!("{}/{}", workspace::DIR, digest.hex())
}

// Each `serve` is installed by the digest of its build, so both ends of a link are one build, as
// Bazel keys its install by a digest of what it ships:
// https://github.com/bazelbuild/bazel/blob/a765dc177f48efb4c9e1b980609b838c9ba27f42/src/main/cpp/startup_options.cc#L754-L762
pub fn command(digest: &Sha256Digest) -> String {
    let mut absent = Vec::new();
    if let Err(error) = frame::write(&mut absent, &Hello::Absent, &[]) {
        unreachable!("a `Vec` takes every byte of a frame with no body: {error}");
    }
    let escaped: Vec<String> = absent.iter().map(|byte| format!("\\{byte:03o}")).collect();
    format!(
        "serve={}/bin/pumpkin\ncd && [ -x \"$serve\" ] && exec \"$serve\" controller serve \"$@\"\nprintf '{}'\n",
        install_of(digest),
        escaped.concat()
    )
}
