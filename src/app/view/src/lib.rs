mod asked;
mod cancel;
mod failure;
mod http;
mod json;
mod page;
pub mod shown;
mod talk;
mod trace;

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::fs::File;
use std::io::{self, Read as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use members::Member;
use progress::Listed;
use provider::RunTag;
use runtime::{Ending, LogFold, ReadError, Readout, Record};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use serde::Deserialize;
use serde_json::{Value, json};
use stdx::Context;
use voice::{next, say};

use self::asked::{Asked, START, allowed, asked};
use self::failure::Failures;
pub use self::http::{ContentType, Status};
use self::http::{Method, Request, Response, Sent};
use self::json::{job_json, listed_json, live_row, record_json, run_json};
use self::talk::Talk;

const LIST_PAGE_RUNS: usize = 100;

const LOG_WINDOW_BYTES: u64 = 1024 * 1024;

const RECENT_LINES: usize = 100;

const HELD_ENDED_RUNS: usize = 8;

pub fn view(runs: Runs, serving: &str, port: Option<u16>) -> Result<Infallible, String> {
    let Runs(source) = runs;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port.unwrap_or(0)))
        .context("binding the view's port on 127.0.0.1 failed")?;
    let port = listener.local_addr().context("the view's port")?.port();
    let token = token()?;
    // The address alone on its line, as a next command is, so that a word-wise selection or a
    // double-click takes it whole, as Jupyter's server prints its own:
    // https://github.com/jupyter-server/jupyter_server/blob/0d1a13b2f5212a9f9da0122a9e7dbaf23f6cfcb7/jupyter_server/serverapp.py#L3202-L3206
    say(format_args!(
        "serving {serving} to this machine alone, until stopped, at\n    \
         http://127.0.0.1:{port}/?t={token}"
    ));
    let mut local = Local {
        source,
        token,
        port,
        cancels: cancel::Cancels::default(),
        page: page::Page::new(),
    };
    serve(&listener, &mut local)
}

pub struct Runs(Source);

impl Runs {
    pub fn here(runs: String, given: bool, at: next::At) -> Self {
        let view = Box::new(View::new(PathBuf::from(&runs), given, at));
        Self(Source::Here {
            view,
            runs_given: runs,
        })
    }

    pub fn controller(remote: Box<dyn Remote>) -> Self {
        Self(Source::Controller(remote))
    }

    pub fn run(&mut self, id: &str) -> Result<Vec<u8>, String> {
        #[derive(Deserialize)]
        struct Refused {
            error: String,
        }
        let response = match &mut self.0 {
            Source::Here { view, .. } => replied(view.run_json(id)),
            Source::Controller(remote) => {
                asked_there(remote.as_mut(), &format!("/api/runs/{id}"), false)
            }
        };
        let Sent { status, body, .. } = response.sent(false);
        if status == Status::Ok {
            return Ok(body);
        }
        let refused = serde_json::from_slice::<Refused>(&body);
        Err(refused.context("reading the view's refusal failed")?.error)
    }
}

pub struct Answering {
    home: PathBuf,
    asks: Member,
    view: Option<View>,
}

impl Answering {
    pub fn new(home: &Path, asks: &Member) -> Self {
        Self {
            home: home.to_owned(),
            asks: asks.clone(),
            view: None,
        }
    }

    pub fn answer(&mut self, target: &str, deflate: bool, at: next::At) -> Viewed {
        let home = &self.home;
        let view = self.view.get_or_insert_with(|| View {
            jobs: Some(Jobs {
                dir: home.join(jobs::JOBS),
                asks: self.asks.clone(),
            }),
            ..View::new(workspace::runs_below(home), false, at.clone())
        });
        view.at = at;
        let response = match Request::get(target, deflate) {
            Ok(request) => api(&request, view),
            Err(refused) => refused,
        };
        let Sent {
            status,
            content_type,
            body,
            deflated,
            immutable: _,
        } = response.sent(deflate);
        Viewed {
            status,
            content_type,
            deflated,
            body,
        }
    }
}

struct Local {
    source: Source,
    token: String,
    port: u16,
    cancels: cancel::Cancels,
    page: page::Page,
}

enum Source {
    Here { view: Box<View>, runs_given: String },
    Controller(Box<dyn Remote>),
}

pub trait Remote {
    fn name(&self) -> &str;
    fn at(&self) -> next::At;
    fn ask(&mut self, target: &str, deflate: bool) -> Result<Viewed, Unviewed>;
    fn start(&mut self) -> Result<String, String>;
}

pub struct Viewed {
    pub status: Status,
    pub content_type: ContentType,
    pub deflated: bool,
    pub body: Vec<u8>,
}

pub enum Unviewed {
    Startable(String),
    Down(String),
    Failed(String),
}

struct View {
    runs: PathBuf,
    given: bool,
    at: next::At,
    jobs: Option<Jobs>,
    ended: BTreeMap<String, Row>,
    held: BTreeMap<String, Held>,
    log_epochs: BTreeMap<String, u64>,
    reads: u64,
    made: u64,
    trace: Vec<trace::Trace>,
}

struct Jobs {
    dir: PathBuf,
    asks: Member,
}

enum Place {
    Here,
    There {
        member: Option<Member>,
        asks: Member,
    },
}

impl Place {
    fn member(&self) -> Option<&Member> {
        match self {
            Self::Here => None,
            Self::There { member, .. } => member.as_ref(),
        }
    }

    /// Not a copy, which has `operator_args`, as only its controller reaches what its run left.
    fn cancels(&self, record: Option<&Record>) -> bool {
        match self {
            Self::Here => record.is_some_and(|record| record.operator_args().is_none()),
            Self::There { member, asks } => member.as_ref() == Some(asks),
        }
    }
}

struct Row {
    record: Record,
    lost: bool,
    json: JsonRow,
}

#[derive(Clone)]
struct JsonRow(Rc<str>);

impl From<Value> for JsonRow {
    fn from(row: Value) -> Self {
        Self(row.to_string().into())
    }
}

struct Held {
    record: Record,
    fold: LogFold,
    readout: Readout,
    talk: Option<Talk>,
    failures: Failures,
    task: Option<String>,
    lines: Vec<u64>,
    recent: VecDeque<(u64, Vec<u8>)>,
    ending: Option<Ending>,
    log_epoch: u64,
    started_over: Option<String>,
    read: u64,
    exchanges: trace::Exchanges,
    ops: trace::Ops,
    made: u64,
}

impl Held {
    fn new(record: Record, log_epoch: u64, made: u64) -> Result<Self, ReadError> {
        let fold = record.fold();
        Ok(Self {
            readout: fold.readout()?,
            fold,
            record,
            talk: None,
            failures: Failures::default(),
            task: None,
            lines: Vec::new(),
            recent: VecDeque::new(),
            ending: None,
            log_epoch,
            started_over: None,
            read: 0,
            exchanges: trace::Exchanges::default(),
            ops: trace::Ops::default(),
            made,
        })
    }

    fn look(&mut self) -> Result<(), ReadError> {
        let (ended, log_epoch) = (self.ending.is_some(), self.log_epoch);
        let ending = self.record.ending()?;
        let changed = ending != self.ending;
        self.ending = ending;
        let taken = self.fold.taken();
        if !ended {
            self.take()?;
        }
        // A reap deletes what an ended run left.
        let left = (self.readout.progress.as_ref())
            .is_some_and(|progress| ended && !progress.all_deleted());
        if changed || left || self.fold.taken() != taken || self.log_epoch != log_epoch {
            self.readout = self.fold.readout()?;
        }
        if self.ending.is_none()
            && let Some(progress) = &mut self.readout.progress
        {
            progress.live_at(progress::now());
        }
        Ok(())
    }

    fn take(&mut self) -> Result<(), ReadError> {
        if self.talk.is_none() {
            let (Some(ir), Some(places)) = (self.record.ir()?, self.record.places()?) else {
                return Ok(());
            };
            let routes = self.record.routes()?;
            self.talk = Some(Talk::new(&ir, &places, routes.as_ref()));
            self.task = Some(ir.name.to_string());
        }
        let Self {
            fold,
            talk,
            failures,
            lines,
            recent,
            exchanges,
            ops,
            ..
        } = self;
        let started_over = fold.take_each(|line| {
            lines.push(line.byte);
            if recent.len() == RECENT_LINES {
                recent.pop_front();
            }
            recent.push_back((line.byte, line.bytes.to_vec()));
            if let Ok(record) = serde_json::from_slice(line.bytes) {
                if let Some(talk) = talk.as_mut() {
                    talk.take(&record);
                    failures.take(line.byte, &record, talk);
                }
                exchanges.take(line.byte, &record);
                ops.take(&record);
            }
        })?;
        if let Some(started_over) = started_over {
            let said = format!("run {}: {started_over}", self.record.id());
            let record = Record::open(self.record.dir())?;
            let ending = self.ending.take();
            *self = Self::new(record, self.log_epoch + 1, self.made)?;
            self.ending = ending;
            self.started_over = Some(said);
            return self.take();
        }
        Ok(())
    }
}

fn token() -> Result<String, String> {
    let mut random = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut urandom| urandom.read_exact(&mut random))
        .context("reading /dev/urandom for the view's token failed")?;
    Ok(format!("{:032x}", u128::from_be_bytes(random)))
}

struct Silent {
    stream: TcpStream,
    accepted: Instant,
}

fn serve(listener: &TcpListener, local: &mut Local) -> Result<Infallible, String> {
    let mut silent: Vec<Silent> = Vec::new();
    loop {
        let (incoming, sent) = wait(listener, &silent)?;
        let mut still = Vec::with_capacity(silent.len());
        for (connection, sent) in silent.into_iter().zip(sent) {
            if sent {
                answer_sent(connection.stream, local);
            } else if connection.accepted.elapsed() < http::IDLE {
                still.push(connection);
            }
        }
        silent = still;
        if incoming {
            match listener.accept() {
                Ok((stream, _)) => silent.push(Silent {
                    stream,
                    accepted: Instant::now(),
                }),
                Err(error) => say(format_args!("accepting a connection failed: {error}")),
            }
        }
    }
}

fn wait(listener: &TcpListener, silent: &[Silent]) -> Result<(bool, Vec<bool>), String> {
    let mut polled = vec![PollFd::new(listener, PollFlags::IN)];
    polled.extend(
        silent
            .iter()
            .map(|connection| PollFd::new(&connection.stream, PollFlags::IN)),
    );
    let timeout = silent.first().map(|first| {
        let left = (first.accepted + http::IDLE).saturating_duration_since(Instant::now());
        let Ok(left) = Timespec::try_from(left) else {
            unreachable!("{left:?}, at most {:?}, fits a `timespec`", http::IDLE)
        };
        left
    });
    match event::poll(&mut polled, timeout.as_ref()) {
        Ok(_) | Err(Errno::INTR) => {}
        Err(error) => return Err(format!("waiting on the view's connections failed: {error}")),
    }
    let ready = |polled: &PollFd<'_>| !polled.revents().is_empty();
    Ok((ready(&polled[0]), polled[1..].iter().map(ready).collect()))
}

fn answer_sent(stream: TcpStream, local: &mut Local) {
    if !stream.peek(&mut [0]).is_ok_and(|bytes| bytes > 0) {
        return;
    }
    if let Err(error) = answer(stream, local) {
        say(format_args!("a connection to the view failed: {error}"));
    }
}

fn answer(stream: TcpStream, local: &mut Local) -> std::io::Result<()> {
    let read = http::read(&stream, Instant::now() + http::STALL)?;
    let (response, deflate) = match read {
        Ok(request) => (route(&request, local), request.deflate),
        Err(refused) => (refused, false),
    };
    http::write(stream, response, deflate)
}

enum Failed {
    NotFound(String),
    Unreadable(String),
    Refused(Response),
}

impl From<String> for Failed {
    fn from(error: String) -> Self {
        Self::Unreadable(error)
    }
}

impl From<ReadError> for Failed {
    fn from(error: ReadError) -> Self {
        Self::Unreadable(error.into())
    }
}

impl Failed {
    fn response(self) -> Response {
        match self {
            Self::NotFound(error) => Response::refused(Status::NotFound, &error),
            Self::Unreadable(error) => Response::refused(Status::InternalServerError, &error),
            Self::Refused(refused) => refused,
        }
    }
}

fn route(request: &Request, local: &mut Local) -> Response {
    if request.method == Method::Get
        && let Some(file) = local.page.file(&request.path)
    {
        return file;
    }
    if request.token.as_deref() != Some(local.token.as_str()) {
        let carries = if request.token.is_some() {
            "a wrong"
        } else {
            "no"
        };
        return Response::refused(
            Status::Unauthorized,
            &format!(
                "the request carries {carries} token in `{}`: give the one in the address that \
                 `pumpkin view` printed as it started",
                http::TOKEN_HEADER
            ),
        );
    }
    let asked = match asked(request) {
        Ok(asked) => asked,
        Err(refused) => return refused,
    };
    let at = match &local.source {
        Source::Here { view, .. } => view.at.clone(),
        Source::Controller(remote) => remote.at(),
    };
    if let Err(refused) = allowed(&asked, request, local.port, &at) {
        return refused;
    }
    match (asked, &mut local.source) {
        (Asked::Cancel { id }, _) => local.cancel(&id),
        (Asked::Cancelling { id }, _) => local.cancels.said(&id),
        (Asked::Start, Source::Here { runs_given, .. }) => Response::refused(
            Status::NotFound,
            &format!(
                "this view serves the runs of a directory, `{runs_given}`, not a controller's: \
                 start a controller by a command that reaches it, which starts it: pumpkin view"
            ),
        ),
        (Asked::Start, Source::Controller(remote)) => match remote.start() {
            Ok(found) => {
                let name = remote.name();
                let said = if found.is_empty() {
                    format!("the `start` of controller `{name}` ran")
                } else {
                    format!("the `start` of controller `{name}` says: {found}")
                };
                Response::json(&json!({ "said": said })).with_status(Status::Accepted)
            }
            Err(error) => Response::refused(Status::BadGateway, &error),
        },
        (asked, Source::Here { view, .. }) => answered(asked, view),
        (_, Source::Controller(remote)) => {
            asked_there(remote.as_mut(), &request.target, request.deflate)
        }
    }
}

fn asked_there(remote: &mut dyn Remote, target: &str, deflate: bool) -> Response {
    match remote.ask(target, deflate) {
        Ok(viewed) => {
            let Viewed {
                status,
                content_type,
                deflated,
                body,
            } = viewed;
            Response::relayed(status, content_type, body, deflated)
        }
        Err(Unviewed::Startable(down)) => {
            let down = format!(
                "{down}: if it is off, start it by `POST {START}`, as the page's \"Start it\" \
                 does, or run a command that reaches it, which starts it: {}",
                next::of_runs("view", &remote.at())
            );
            let down = json!({ "error": down, "start": START });
            Response::json(&down).with_status(Status::ServiceUnavailable)
        }
        Err(Unviewed::Down(down)) => Response::refused(Status::ServiceUnavailable, &down),
        Err(Unviewed::Failed(error)) => Response::refused(Status::BadGateway, &error),
    }
}

fn api(request: &Request, view: &mut View) -> Response {
    match asked(request) {
        Ok(asked) => answered(asked, view),
        Err(refused) => refused,
    }
}

fn answered(asked: Asked, view: &mut View) -> Response {
    let answered = match asked {
        Asked::Runs { before } => {
            let reply = view.runs_json(before.as_deref());
            view.drop_ended();
            return reply.unwrap_or_else(Failed::response);
        }
        Asked::Run { id } => view.run_json(id.as_str()),
        Asked::Since { id, log, log_epoch } => view.since_json(&id, log, log_epoch),
        Asked::Log { id, at, log_epoch } => view.log_json(&id, at, log_epoch),
        Asked::Start => {
            return Response::refused(
                Status::NotFound,
                "the view on a controller starts nothing: start it from the page that `pumpkin \
                 view` serves",
            );
        }
        Asked::Cancel { id } | Asked::Cancelling { id } => {
            return Response::refused(
                Status::NotFound,
                &format!(
                    "the view on a controller answers no cancel: cancel run {} from the page \
                     that `pumpkin view` serves, or run: {}",
                    id.as_str(),
                    next::of_run("cancel", &view.at, id.as_str())
                ),
            );
        }
        Asked::Trace { id, asked } => match view.trace(&id, asked) {
            Ok(trace::Answer::Json(json)) => Ok(json),
            Ok(trace::Answer::Bytes(bytes)) => return bytes,
            Err(failed) => Err(failed),
        },
    };
    view.drop_ended();
    replied(answered)
}

fn replied(answered: Result<Value, Failed>) -> Response {
    answered.map_or_else(Failed::response, |json| Response::json(&json))
}

impl View {
    fn new(runs: PathBuf, given: bool, at: next::At) -> Self {
        Self {
            runs,
            given,
            at,
            jobs: None,
            ended: BTreeMap::new(),
            held: BTreeMap::new(),
            log_epochs: BTreeMap::new(),
            reads: 0,
            made: 0,
            trace: Vec::new(),
        }
    }

    fn runs_json(&mut self, before: Option<&str>) -> Result<Response, Failed> {
        let mut names = if !self.given && !self.runs.try_exists().context(self.runs.display())? {
            Vec::new()
        } else {
            Record::names(&self.runs)?
        };
        if let Some(jobs) = &self.jobs {
            names.extend(jobs::ids(&jobs.dir)?);
            names.sort_unstable();
            names.dedup();
        }
        let older = names.iter().rev();
        let mut page = older.filter(|name| before.is_none_or(|before| name.as_str() < before));
        let mut rows = Vec::new();
        let mut last = None;
        for name in page.by_ref() {
            last = Some(name.clone());
            let row = self
                .row(name)
                .or_else(|error| self.unread_row(name, error).map(Some))
                .unwrap_or_else(|error| Some(json!({ "id": name, "error": error }).into()));
            rows.extend(row);
            if rows.len() == LIST_PAGE_RUNS {
                break;
            }
        }
        let next = if page.next().is_some() { last } else { None };
        // Append completed JSON values as Git's json_writer does. A cached row is already encoded.
        // https://github.com/git/git/blob/5d826e972970a784bd7a7bdf587512510097b8c7/json-writer.c#L350-L355
        let mut body = format!(r#"{{"next":{},"runs":["#, json!(next));
        body.reserve(rows.iter().map(|row| row.0.len() + 1).sum::<usize>() + 2);
        for (at, row) in rows.iter().enumerate() {
            if at > 0 {
                body.push(',');
            }
            body.push_str(&row.0);
        }
        body.push_str("]}");
        Ok(Response::json_text(body))
    }

    fn unread_row(&self, id: &str, error: ReadError) -> Result<JsonRow, String> {
        let listed = Listed::unread(&self.runs.join(id), error)?;
        let row = progress::Row::of(id, &listed, progress::now(), &self.at);
        Ok(listed_json(&self.membered(row)?, None).into())
    }

    fn place(&self, id: &str) -> Result<Place, String> {
        let Some(Jobs { dir, asks }) = &self.jobs else {
            return Ok(Place::Here);
        };
        Ok(Place::There {
            member: jobs::run_member(&dir.join(id))?,
            asks: asks.clone(),
        })
    }

    fn job(&self, id: &str) -> Result<Option<progress::Row>, String> {
        let Some(jobs) = &self.jobs else {
            return Ok(None);
        };
        let (job, record) = (jobs.dir.join(id), self.runs.join(id).join("record.json"));
        if !job.try_exists().context(job.display())?
            || record.try_exists().context(record.display())?
        {
            return Ok(None);
        }
        let listed = progress::listing::job_listed(jobs::running(id)?);
        let row = progress::Row::of(id, &listed, progress::now(), &self.at);
        self.membered(row).map(Some)
    }

    fn membered(&self, mut row: progress::Row) -> Result<progress::Row, String> {
        if let Some(jobs) = &self.jobs {
            row.member = jobs::run_member(&jobs.dir.join(&row.id))?;
        }
        Ok(row)
    }

    fn row(&mut self, id: &str) -> Result<Option<JsonRow>, ReadError> {
        if let Some(row) = self.ended.get(id) {
            if !row.lost || row.record.ending()? == Some(Ending::Lost) {
                return Ok(Some(row.json.clone()));
            }
            self.ended.remove(id);
        }
        let record = if self.held.contains_key(id) {
            None
        } else {
            let dir = self.runs.join(id);
            let has = dir.join("record.json").try_exists();
            let has = has.map_err(|error| ReadError::Failed(format!("{}: {error}", dir.display())));
            if !has? {
                let job = self.job(id).map_err(ReadError::Failed)?;
                return Ok(job.map(|row| listed_json(&row, None).into()));
            }
            let record = Record::open(&dir)?;
            if let Some(ending) = record.ending()? {
                return self.ended_row(record, ending).map(Some);
            }
            Some(record)
        };
        let at = self.at.clone();
        let held = self.looked(id, record)?;
        match &held.ending {
            None => {
                let row = live_row(held, &at);
                let started_over = held.started_over.clone();
                let row = self.membered(row).map_err(ReadError::Failed)?;
                Ok(Some(listed_json(&row, started_over.as_deref()).into()))
            }
            Some(ending) => {
                let ending = ending.clone();
                let record = Record::open(held.record.dir())?;
                self.ended_row(record, ending).map(Some)
            }
        }
    }

    fn ended_row(&mut self, record: Record, ending: Ending) -> Result<JsonRow, ReadError> {
        let at = self.at.clone();
        let now = progress::now();
        let lost = ending == Ending::Lost;
        let used = record.used()?;
        let progress = match used {
            Some(_) => None,
            None => record.progress()?.progress,
        };
        let listed = Listed::of(&record, record.task()?, Some(ending), progress, used);
        let row = progress::Row::of(record.id(), &listed, now, &at);
        let id = record.id().to_owned();
        let row = self.membered(row).map_err(ReadError::Failed)?;
        let json = JsonRow::from(listed_json(&row, None));
        let row = Row {
            record,
            lost,
            json: json.clone(),
        };
        self.ended.insert(id, row);
        Ok(json)
    }

    fn held(&mut self, id: &str) -> Result<&mut Held, Failed> {
        self.reads += 1;
        let record = if self.held.contains_key(id) {
            None
        } else {
            Some(self.record(id)?)
        };
        let reads = self.reads;
        let held = self.looked(id, record)?;
        held.read = reads;
        Ok(held)
    }

    fn record(&self, id: &str) -> Result<Record, Failed> {
        let dir = self.runs.join(id);
        let path = dir.join("record.json");
        let has = match path.try_exists() {
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(false),
            has => has,
        };
        if !has.context(path.display())? {
            return Err(Failed::NotFound(format!(
                "no run that this view serves matches `{id}`: name the id of one that its list \
                 shows"
            )));
        }
        Record::open(&dir).map_err(|error| match error {
            ReadError::Form(error) => Failed::NotFound(error),
            ReadError::Failed(error) => Failed::Unreadable(error),
        })
    }

    fn looked(&mut self, id: &str, record: Option<Record>) -> Result<&mut Held, ReadError> {
        let log_epoch = self.log_epochs.get(id).copied().unwrap_or(0);
        let made = self.made + 1;
        let mut held = match (self.held.remove(id), record) {
            (Some(held), _) => held,
            (None, Some(record)) => Held::new(record, log_epoch, made)?,
            (None, None) => Held::new(Record::open(&self.runs.join(id))?, log_epoch, made)?,
        };
        self.made = self.made.max(held.made);
        held.look()?;
        if held.log_epoch != log_epoch {
            self.log_epochs.insert(id.to_owned(), held.log_epoch);
        }
        Ok(self.held.entry(id.to_owned()).or_insert(held))
    }

    fn run_json(&mut self, id: &str) -> Result<Value, Failed> {
        let place = self.place(id)?;
        if let Some(job) = self.job(id)? {
            return Ok(job_json(&job, &self.at, &place));
        }
        let at = self.at.clone();
        Ok(run_json(self.held(id)?, &at, &place))
    }

    fn since_json(
        &mut self,
        id: &RunTag,
        log: u64,
        log_epoch: Option<u64>,
    ) -> Result<Value, Failed> {
        let place = self.place(id.as_str())?;
        if let Some(job) = self.job(id.as_str())? {
            if !job.live() {
                return Ok(json!({ "end": 0, "live": false }));
            }
            let run = job_json(&job, &self.at, &place);
            return Ok(json!({ "end": 0, "live": true, "run": run }));
        }
        let at = self.at.clone();
        let held = self.held(id.as_str())?;
        let end = held.fold.taken();
        let live = held.ending.is_none();
        let from = line_at(held, log, log_epoch)?;
        if log == end && !live {
            return Ok(json!({ "end": end, "live": live }));
        }
        let mut reply = if log == end {
            json!({ "end": end })
        } else {
            window_json(held, from)?
        };
        reply["live"] = json!(live);
        reply["run"] = run_json(held, &at, &place);
        Ok(reply)
    }

    fn log_json(&mut self, id: &RunTag, at: u64, log_epoch: Option<u64>) -> Result<Value, Failed> {
        let held = self.held(id.as_str())?;
        let at = line_at(held, at, log_epoch)?;
        Ok(window_json(held, at)?)
    }

    fn drop_ended(&mut self) {
        let mut ended: Vec<(u64, String)> = (self.held.iter())
            .filter(|(_, held)| held.ending.is_some())
            .map(|(id, held)| (held.read, id.clone()))
            .collect();
        ended.sort_unstable();
        let dropped = ended.len().saturating_sub(HELD_ENDED_RUNS);
        for (_, id) in &ended[..dropped] {
            self.held.remove(id);
        }
    }
}

impl Local {
    fn cancel(&mut self, id: &RunTag) -> Response {
        match &self.source {
            Source::Here { view, .. } => {
                if let Err(failed) = view.record(id.as_str()) {
                    return failed.response();
                }
                self.cancels.start(id, &view.at)
            }
            Source::Controller(remote) => self.cancels.start(id, &remote.at()),
        }
    }
}

fn line_at(held: &Held, byte: u64, log_epoch: Option<u64>) -> Result<usize, Failed> {
    if log_epoch.is_some_and(|log_epoch| log_epoch != held.log_epoch) {
        let error = format!(
            "run {}'s log started over since the reply that gave byte {byte}: read the run \
             again, and its log from byte 0",
            held.record.id()
        );
        let refused = json!({ "error": error, "log_epoch": held.log_epoch });
        return Err(Failed::Refused(
            Response::json(&refused).with_status(Status::Conflict),
        ));
    }
    let end = held.fold.taken();
    if byte == end {
        return Ok(held.lines.len());
    }
    held.lines.binary_search(&byte).map_err(|_| {
        Failed::Refused(Response::refused(
            Status::BadRequest,
            &format!(
                "byte {byte} starts no line of run {}'s log, which is read to byte {end}: \
                 expected 0, or a byte that an answer gave",
                held.record.id()
            ),
        ))
    })
}

fn window_json(held: &Held, from: usize) -> Result<Value, String> {
    let end = held.fold.taken();
    let starts = &held.lines[from..];
    let mut read = from..from;
    if let Some(&start) = starts.first() {
        let ends = starts[1..].iter().copied().chain([end]);
        let within = ends.take_while(|end| end - start <= LOG_WINDOW_BYTES);
        read.end += within.count().max(1);
    }
    let next = held.lines.get(read.end).copied().unwrap_or(end);
    let mut reply = json!({ "end": end, "next": next });
    // Move the parsed records into the reply: `json!` would serialize each into a second tree.
    // https://github.com/serde-rs/json/blob/44d9c53e2507636c0c2afee0c9c132095dddb7df/src/macros.rs#L277-L279
    reply["records"] = Value::Array(lines(held, read)?);
    Ok(reply)
}

fn lines(held: &Held, read: std::ops::Range<usize>) -> Result<Vec<Value>, String> {
    let past = held
        .lines
        .get(read.end)
        .copied()
        .unwrap_or(held.fold.taken());
    let starts = &held.lines[read];
    let Some(&start) = starts.first() else {
        return Ok(Vec::new());
    };
    let held_from = held.recent.front().map(|(byte, _)| *byte);
    if held_from.is_some_and(|held_from| held_from <= start) {
        let recent = held.recent.iter().skip_while(|(byte, _)| *byte < start);
        let records = recent.take(starts.len());
        let records = records.map(|(byte, line)| record_json(*byte, line));
        return Ok(records.collect());
    }
    let lines = held.record.log_lines(start..past)?;
    let records = lines.iter().map(|(byte, line)| record_json(*byte, line));
    Ok(records.collect())
}

fn when(record: &Value) -> Option<f64> {
    let nanos = |name: &str| record[name].as_str()?.parse::<u64>().ok();
    let nanos = nanos("observed_ns").or_else(|| nanos("at_ns"))?;
    Some(Duration::from_nanos(nanos).as_secs_f64())
}
