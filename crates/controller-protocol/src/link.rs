//! The link between a client and its controller: `pumpkin controller serve`, of the client's own
//! build, on the standard input and output of one `ssh`, in [`schema::frame`]'s frames.
//!
//! `serve` speaks first, a [`Hello`], whose form never changes. Then the client asks one
//! [`Request`] at a time, and each gets its own [`Request::Answer`], whose body, if it has one,
//! follows in frames of its own, or a refusal. A group of uploads gets its answers in order. A
//! follow, a cancel and a reap get theirs streamed, item by item, as each happens, and a refusal
//! may end the stream at any item.
//! A start names the job it starts, so a client whose link ends before an answer is whole may
//! ask again over another.
//!
//! The `ssh` runs [`command`], which runs the `serve` installed below the controller user's home
//! by the SHA-256 of the manifest of the client's executable and the files beside it, so that
//! both ends are always one build, as Bazel keys its install by a digest of what it ships
//! (<https://github.com/bazelbuild/bazel/blob/a765dc177f48efb4c9e1b980609b838c9ba27f42/src/main/cpp/startup_options.cc#L754-L762>).
//! With none there, the command says [`Hello::Absent`], and the client uploads its build
//! into [`install`] and links again.

pub mod copy;
mod health;
pub mod store;

use std::io::{self, Read, Write};
use std::time::SystemTime;

use controller_link::cancel;
use controller_link::stream::{self, Head, Part, Unanswered, write_parts};
use members::Member;
use progress::{Listing, Unlisted};
use reap::{Reaping, RunReaped};
use schema::frame;
use schema::ir::Sha256Digest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use view::{ContentType, Status, Viewed};

pub use self::health::{Health, HealthDisks, HealthDrain, HealthRequest};

/// The controller's user, which runs every Pumpkin process there.
pub const USER: &str = "pumpkin";

// Room for a job's keys and configuration.
pub const MAX_REQUEST_BODY_BYTES: usize = 16 << 20;

pub type CancelAnswer = cancel::Answer<RunReaped>;

/// What `serve` says first, in a frame with no body.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Hello {
    /// It answers what follows.
    Serving,
    /// The controller has no `serve` of the client's build, so [`command`] printed this.
    Absent,
}

/// A request, which `serve` answers with its [`Request::Answer`], or refuses.
pub trait Request {
    type Answer;
    /// The answer's head: an enum tagged by `type`, as [`Head`] is, by tags of its own, so that no
    /// other request's answer reads as one.
    type Head: Serialize + DeserializeOwned;

    /// The request as it crosses.
    fn ask(self) -> Ask;

    /// The head of `answer`, and its body, of the length that the head gives.
    fn sent(answer: Self::Answer) -> io::Result<(Self::Head, Vec<u8>)>;

    /// The answer that `head` begins, with its body, if it has one, read from `input`.
    fn received(head: Self::Head, input: &mut impl Read) -> Result<Self::Answer, Unanswered>;
}

/// A request's head, followed by its body in frames of their own.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Ask {
    Copy(copy::CopyRequest),
    Copied(copy::CopiedRequest),
    Follow {
        id: String,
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
    /// The length of the body that follows the request in frames of its own, read whole before the
    /// request takes effect; refused over [`MAX_REQUEST_BODY_BYTES`].
    pub fn buffered_bytes(&self) -> io::Result<usize> {
        let bytes = match self {
            Self::Copy(copy) => copy.held_bytes,
            Self::Start(start) => start.body_bytes,
            Self::Cancel(request) => request.modal_bytes.unwrap_or(0),
            Self::Reap(request) => request.modal_bytes.unwrap_or(0),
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

    /// Reads the buffered body before the request takes effect. A `Put` streams its own body.
    pub fn read_buffered_body(&self, input: &mut impl Read) -> io::Result<Vec<u8>> {
        let bytes = self.buffered_bytes()?;
        let mut body = Vec::new();
        store::Parts::new(input, bytes as u64).read_to_end(&mut body)?;
        Ok(body)
    }
}

/// A listing of the runs there, as `ls` lists them.
///
/// It lists the runs, and the jobs yet to start one, whose ids start with one of `prefixes`, or all
/// with none, with those that ended before [`progress::listed_since`] by `serve`'s clock named only
/// as older. Their commands to run next name `controller`, the client's name for the controller.
#[derive(Serialize, Deserialize)]
pub struct ListRequest {
    pub prefixes: Vec<String>,
    /// Whether to list each run, not only those that are live or ended within the last day.
    pub all: bool,
    pub controller: config::controller::Name,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListedHead {
    /// The [`Listed`]'s JSON, in a body of `body_bytes`.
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

/// The runs that `serve` listed, and those that it couldn't list.
#[derive(Serialize, Deserialize)]
pub struct Listed {
    pub listing: Listing,
    pub unlisted: Vec<Unlisted>,
}

/// The runs' jobs there, as `jobs::ids` lists them, each with its member.
#[derive(Serialize, Deserialize)]
pub struct JobsRequest {}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobsHead {
    /// The [`Jobs`]' JSON, in a body of `body_bytes`, as it may outgrow a frame's message.
    Jobs { body_bytes: u64 },
}

/// The jobs there, and the member that `serve` acts for.
#[derive(Serialize, Deserialize)]
pub struct Jobs {
    pub member: Member,
    pub jobs: Vec<Job>,
}

/// A run's job, and whom it names as the member who started it.
#[derive(Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub owner: Owner,
}

/// When job `id` started, which is when its id was minted, or `None` if it is no id.
pub fn started(id: &str) -> Option<SystemTime> {
    runtime::minted(id).and_then(|since| SystemTime::UNIX_EPOCH.checked_add(since))
}

/// The member that a job names.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Owner {
    Member {
        member: Member,
    },
    /// What names it can't be read, for the reason that `error` gives.
    Unread {
        error: String,
    },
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

/// The body holds one key per upstream, in name order, the optional Modal file, then the job's
/// JSON. A repeat of the same id leaves the first job alone.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct StartRequest {
    body_bytes: usize,
    credential_bytes: usize,
}

#[derive(Serialize, Deserialize)]
pub struct JobStart {
    pub id: String,
    pub repo: String,
    pub tree: Sha256Digest,
    pub install: Sha256Digest,
    pub words: Vec<String>,
    pub sent: config::Sent,
    pub key_bytes: Vec<usize>,
    pub modal_bytes: Option<usize>,
}

impl StartRequest {
    pub fn encode(start: &JobStart, body: &mut Vec<u8>) -> Result<Self, String> {
        let credential_bytes = body.len();
        serde_json::to_writer(&mut *body, start)
            .map_err(|error| format!("writing the job's start: {error}"))?;
        Ok(Self {
            body_bytes: body.len(),
            credential_bytes,
        })
    }

    pub fn decode(self, body: &[u8]) -> Result<(JobStart, &[u8]), String> {
        let (credentials, job) = body
            .split_at_checked(self.credential_bytes)
            .ok_or("the job's credentials exceed its request body")?;
        let start: JobStart = serde_json::from_slice(job)
            .map_err(|error| format!("reading the job's start: {error}"))?;
        let bytes = start
            .key_bytes
            .iter()
            .try_fold(start.modal_bytes.unwrap_or(0), |sum, key| {
                sum.checked_add(*key)
            });
        if bytes != Some(credentials.len()) {
            return Err("the job gives a different length for its credentials".to_owned());
        }
        Ok((start, credentials))
    }
}

pub enum StartAnswer {
    Started { unrecorded: Option<String> },
    AlreadyStarted,
    Unconfirmed { message: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StartHead {
    /// The job started, though the controller couldn't record that it did, for the reason that
    /// `unrecorded` gives, if any.
    Started {
        unrecorded: Option<String>,
    },
    AlreadyStarted,
    Unconfirmed {
        message: String,
    },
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

/// Stops a job, with the optional Modal credentials needed to reap its run. Unless
/// `any_member`, a job of another member than the one `serve` acts for is refused.
#[derive(Clone, Serialize, Deserialize)]
pub struct CancelRequest {
    pub id: String,
    pub any_member: bool,
    pub modal_bytes: Option<usize>,
}

/// Reaps the ended or lost runs that this build wrote there, with the optional Modal credentials
/// needed to reach their providers.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct ReapRequest {
    pub modal_bytes: Option<usize>,
}

/// What `serve` streams in answer to a [`ReapRequest`]: a [`Self::Run`] for each run, as it is
/// reaped, then [`Self::Reaped`].
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReapHead {
    /// What came of a run, a [`Reaping`]'s JSON, in a body of `body_bytes`.
    Run { body_bytes: u64 },
    /// The reap is whole.
    Reaped,
}

impl ReapRequest {
    /// Writes what came of a run, as the answer's next [`ReapHead::Run`].
    pub fn write_run(output: &mut impl Write, reaping: &Reaping) -> io::Result<()> {
        stream::json::write(output, |body_bytes| ReapHead::Run { body_bytes }, reaping)
    }

    /// Reads the answer to a reap, once sent, giving `reported` what came of each run as it
    /// arrives; or the message of its refusal, or `reported`'s error.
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

/// A `GET` of the view's data of the runs there ([`view`]).
///
/// `target` is a path with an optional query, and the body may come deflated if `deflate`. What
/// fails, such as a run that isn't there, is answered with the view's status for it, never refused.
#[derive(Serialize, Deserialize)]
pub struct ViewRequest {
    pub target: String,
    pub deflate: bool,
    /// The client's name for the controller, which the reply's commands to run next name.
    pub controller: config::controller::Name,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewedHead {
    /// The view's reply, whose body is of `body_bytes`.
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
        // The client's view writes both into the head of its own response, so text that no view
        // sends, such as a line break that starts another header, is refused.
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

/// Writes the answer to `request` that `answering` gives, or the refusal of the message it
/// returns.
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

/// The install of the build whose manifest has the SHA-256 `digest`, relative to the controller
/// user's home.
///
/// Its `bin/` holds the build's files whole. Its `pumpkin` is the build's `serve`, and each job of
/// the build runs it.
pub fn install(digest: &Sha256Digest) -> String {
    format!("{}/{}", workspace::DIR, digest.hex())
}

/// The command that a link's `ssh` runs on the controller.
///
/// It runs the `serve` installed there for the build whose manifest has the SHA-256 `digest`, or
/// prints the frame of [`Hello::Absent`] if it is missing. `serve` takes the shell's positional
/// parameters, which the controller's forced command gives
/// ([`members::Members::authorized_keys`]), as `--member <name>`.
pub fn command(digest: &Sha256Digest) -> String {
    let mut absent = Vec::new();
    if let Err(error) = frame::write(&mut absent, &Hello::Absent, &[]) {
        unreachable!("a `Vec` takes every byte of a frame with no body: {error}");
    }
    // Each byte as the octal escape that `printf` reads in its format, so that none is the shell's.
    let escaped: Vec<String> = absent.iter().map(|byte| format!("\\{byte:03o}")).collect();
    format!(
        "serve={}/bin/pumpkin\ncd && [ -x \"$serve\" ] && exec \"$serve\" controller serve \"$@\"\nprintf '{}'\n",
        install(digest),
        escaped.concat()
    )
}
