mod body;
mod copy;
mod follow;
mod reaping;

use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::time::{Duration, SystemTime};

use controller_link::stream::refuse;
use controller_protocol::link::copy::CopiedRequest;
use controller_protocol::link::store::PutAnswer;
use controller_protocol::link::{
    self, Ask, Health, HealthDrain, HealthRequest, Hello, Job, Jobs, JobsRequest, ListRequest,
    Listed, Owner,
};
use jobs::JOBS;
use members::Member;
use progress::{Entry, Listing, Row, Unlisted};
use provider::{RunTag, UnixTime};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use schema::frame;
use stdx::Context as _;
use view::Answering;
use voice::{Exit, next, say};

pub use self::copy::open_file;
use crate::machine;

const IDLE: Duration = Duration::from_mins(1);

/// `pumpkin-admin idle` stops the machine neither while this is locked nor soon after its time.
pub const WORKED: &str = ".worked";

pub fn serve(member: &Member) -> Result<Exit, String> {
    let home = workspace::home("run `serve` as the controller's user, whose home holds the runs")?;
    let mut output = io::stdout().lock();
    // A machine that shuts down gives a login no such directory, so the client has to try again.
    if jobs::runtime_dir().is_err() {
        delivered(frame::write(&mut output, &Hello::Leaving, &[]))?;
        return Ok(Exit::Success);
    }
    let mut marks = Marks::default();
    marks.mark();
    let stdin = io::stdin().as_fd().try_clone_to_owned();
    let mut input = BufReader::new(File::from(stdin.context("the standard input")?));
    if !delivered(frame::write(&mut output, &Hello::Serving, &[]))? {
        return Ok(Exit::Success);
    }
    requests(&mut input, &mut output, &home, member, &mut marks)
}

fn requests(
    input: &mut BufReader<File>,
    output: &mut impl Write,
    home: &Path,
    member: &Member,
    marks: &mut Marks,
) -> Result<Exit, String> {
    let mut view = Answering::new(home, member);
    while arrives(input)? {
        let ask = match request_head(input) {
            Ok(Some(ask)) => ask,
            Ok(None) => break,
            Err(error) => return invalid_request(output, error),
        };
        marks.mark();
        let _working = works(&ask).then(|| Working::begin(home));
        let body = match body::buffered(&ask, input) {
            Ok(body) => body,
            Err(error) => return invalid_request(output, error),
        };
        let written = match ask {
            Ask::Copy(request) => copy::answer(output, home, &request, &body),
            Ask::Copied(request) => {
                link::answer(output, request, |CopiedRequest { id, revision }| {
                    crate::job::mark_copied(home, &id, member, &revision)
                })
            }
            Ask::Lacks(request) => link::answer(output, request, |request| {
                crate::job::store::lacks(&home.join(crate::job::STORE), &request.manifest, &body)
            }),
            Ask::Put(put) => match receive_put(home, &put, input) {
                Ok(Ok(answer)) => frame::write(output, &answer, &[]),
                Ok(Err(message)) => refuse(output, message),
                Err(error) => match error.kind() {
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => break,
                    _ => return invalid_request(output, error),
                },
            },
            Ask::Puts { blobs } => match receive_group(home, &blobs, input) {
                Ok(answers) => output.write_all(&answers).and_then(|()| output.flush()),
                Err(error) => match error.kind() {
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => break,
                    _ => return invalid_request(output, error),
                },
            },
            Ask::Start(request) => link::answer(output, request, |request| {
                let (start, files) = request.decode(&body)?;
                crate::job::start(home, start, &files, member)
            }),
            Ask::Reap(request) => reaping::reap(output, home, &request, &body, member),
            Ask::Cancel(request) => reaping::cancel(output, home, &request, &body, member),
            Ask::Follow {
                id,
                log_from_bytes,
                after_cut,
            } => follow::answer(output, home, &id, log_from_bytes, after_cut),
            Ask::Health(request) => link::answer(output, request, |HealthRequest {}| health(home)),
            Ask::Jobs(request) => {
                link::answer(output, request, |JobsRequest {}| jobs(home, member))
            }
            Ask::List(request) => link::answer(output, request, |request| listed(home, request)),
            Ask::View(request) => link::answer(output, request, |request| {
                let at = next::At::Controller {
                    program: request.program,
                    config: request.config,
                    name: request.controller.into(),
                };
                Ok(view.answer(&request.target, request.deflate, at))
            }),
        };
        if !delivered(written)? {
            break;
        }
    }
    Ok(Exit::Success)
}

fn jobs(home: &Path, member: &Member) -> Result<Jobs, String> {
    let dir = home.join(JOBS);
    let ids = jobs::ids(&dir)?;
    // A job's directory is named by its run's tag, so another name there isn't a job's.
    let tags = ids.into_iter().filter_map(|id| RunTag::try_from(id).ok());
    let jobs = tags.map(|id| {
        let owner = Owner::from(jobs::member(&dir.join(id.as_str())));
        Job { id, owner }
    });
    Ok(Jobs {
        member: member.clone(),
        jobs: jobs.collect(),
    })
}

fn request_head(input: &mut impl io::Read) -> io::Result<Option<Ask>> {
    match frame::read::<Ask>(input)? {
        None => Ok(None),
        Some((ask, body)) if body.is_empty() => Ok(Some(ask)),
        Some((_, body)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a request has a {}-byte body", body.len()),
        )),
    }
}

fn invalid_request(output: &mut impl Write, error: impl std::fmt::Display) -> Result<Exit, String> {
    let message = format!("{error}: expected a request of this pumpkin");
    delivered(refuse(output, message))?;
    Ok(Exit::Failure)
}

fn receive_put(
    home: &Path,
    put: &link::store::Put,
    input: &mut impl io::Read,
) -> io::Result<Result<PutAnswer, String>> {
    let mut parts = body::Parts::new(input, put.body_bytes()?);
    let stored = crate::job::store::put(
        &home.join(crate::job::STORE),
        &put.digest,
        put.from,
        put.size_bytes,
        &mut parts,
    );
    parts.finish()?;
    Ok(stored)
}

fn receive_group(
    home: &Path,
    puts: &[link::store::Put],
    input: &mut impl io::Read,
) -> io::Result<Vec<u8>> {
    body::check_group(puts)?;
    let mut answers = Vec::new();
    let mut failed = false;
    for put in puts {
        if failed {
            body::Parts::new(input, put.body_bytes()?).finish()?;
        } else {
            let stored = receive_put(home, put, input)?;
            failed = !matches!(stored, Ok(PutAnswer::Stored));
            match stored {
                Ok(answer) => frame::write(&mut answers, &answer, &[])?,
                Err(error) => refuse(&mut answers, error)?,
            }
        }
    }
    Ok(answers)
}

fn delivered(written: io::Result<()>) -> Result<bool, String> {
    match written {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error).context("writing to the standard output failed"),
    }
}

fn arrives(input: &BufReader<File>) -> Result<bool, String> {
    if !input.buffer().is_empty() {
        return Ok(true);
    }
    ready(input.get_ref(), PollFlags::IN, IDLE).context("polling the standard input failed")
}

fn ready(fd: &impl AsFd, events: PollFlags, timeout: Duration) -> io::Result<bool> {
    let Ok(timeout) = Timespec::try_from(timeout) else {
        unreachable!("{timeout:?} fits a timespec")
    };
    let mut polled = [PollFd::new(fd, events)];
    loop {
        match event::poll(&mut polled, Some(&timeout)) {
            Ok(count) => return Ok(count != 0),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[derive(Default)]
struct Marks {
    failed: bool,
}

impl Marks {
    fn mark(&mut self) {
        if let Err(error) = mark_used()
            && !self.failed
        {
            self.failed = true;
            say(error);
        }
    }
}

fn works(ask: &Ask) -> bool {
    match ask {
        Ask::Copy(_)
        | Ask::Start(_)
        | Ask::Cancel(_)
        | Ask::Reap(_)
        | Ask::Lacks(_)
        | Ask::Put(_)
        | Ask::Puts { .. } => true,
        Ask::Copied(_)
        | Ask::Follow { .. }
        | Ask::Health(_)
        | Ask::Jobs(_)
        | Ask::List(_)
        | Ask::View(_) => false,
    }
}

struct Working(Option<File>);

impl Working {
    fn begin(home: &Path) -> Self {
        let path = home.join(WORKED);
        let locked = machine::mark(&path).and_then(|worked| {
            worked.lock_shared().context(path.display())?;
            Ok(worked)
        });
        Self(locked.map_err(say).ok())
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        if let Some(worked) = &self.0 {
            let _ = worked.set_modified(SystemTime::now());
        }
    }
}

fn mark_used() -> Result<(), String> {
    let exe = workspace::exe("expected it to mark its install as used")?;
    let Some(install) = exe.parent().and_then(Path::parent) else {
        return Err(format!("{} is in no install's `bin/`", exe.display()));
    };
    let marked = File::open(install).and_then(|dir| dir.set_modified(SystemTime::now()));
    marked.context(install.display())
}

fn health(home: &Path) -> Result<Health, String> {
    let up_seconds = machine::up_seconds()?;
    let disks = crate::job::Volumes::discover(home)?.health_disks()?;
    let drain = crate::job::drain_status()
        .and_then(|drain| drain.ok().flatten())
        .map(HealthDrain::from);
    let failed = machine::failed_units()?;
    Ok(Health {
        up_seconds,
        disks,
        failed,
        drain,
    })
}

fn listed(home: &Path, request: ListRequest) -> Result<Listed, String> {
    let ListRequest {
        prefixes,
        all,
        controller,
        config,
        program,
    } = request;
    let at = &next::At::Controller {
        program,
        config,
        name: controller.into(),
    };
    let prefixes = &prefixes[..];
    let now = progress::now();
    let since = progress::listed_since(prefixes, all, now);
    let runs = workspace::runs_below(home);
    let (mut listing, mut unlisted) =
        progress::listing::listed_in(&runs, false, prefixes, since, now, at)?;
    unstarted(home, prefixes, since, now, at, &mut listing)?;
    let jobs = home.join(JOBS);
    listing.runs.retain(|id, entry| {
        let Entry::Row(row) = entry else {
            return true;
        };
        match jobs::run_member(&jobs.join(id)) {
            Ok(member) => {
                row.member = member;
                true
            }
            Err(error) => {
                unlisted.push(Unlisted {
                    id: id.clone(),
                    unread: row.unread.take(),
                    message: format!("run {id}: {error}"),
                });
                false
            }
        }
    });
    Ok(Listed { listing, unlisted })
}

fn unstarted(
    home: &Path,
    prefixes: &[String],
    since: Option<UnixTime>,
    now: UnixTime,
    at: &next::At,
    listing: &mut Listing,
) -> Result<(), String> {
    let jobs = home.join(JOBS);
    for id in jobs::ids(&jobs)? {
        if !progress::listing::picked(prefixes, &id) || listing.runs.contains_key(&id) {
            continue;
        }
        let listed = progress::listing::job_listed(jobs::running(&id)?);
        if matches!(listed, progress::Listed::Unstarted)
            && !logged_since(&jobs.join(&id).join("log"), since)?
        {
            listing.runs.insert(id, Entry::Older);
            continue;
        }
        let row = Row::of(&id, &listed, now, at);
        listing.runs.insert(id, Entry::Row(Box::new(row)));
    }
    Ok(())
}

fn exists(path: &Path) -> Result<bool, String> {
    path.try_exists().context(path.display())
}

fn logged_since(log: &Path, since: Option<UnixTime>) -> Result<bool, String> {
    let Some(since) = since else {
        return Ok(true);
    };
    Ok(modified(log)?.is_none_or(|modified| modified >= since))
}

fn modified(path: &Path) -> Result<Option<UnixTime>, String> {
    match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(time) => Ok(Some(UnixTime::of(time).unwrap_or(UnixTime::EPOCH))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context(path.display()),
    }
}
