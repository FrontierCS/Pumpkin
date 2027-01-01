//! A run's files live in a directory named for its ID, as docs/record.md says.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use decision::PayloadRef;
pub use exchange::{Exchange, KeptPart, KeptRequest};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use log::{Place, Readout};
use placement::{ByProvider, Placed, Placement};
use provider::{Provider, Ready, RunTag, UnixTime};
pub use read_error::ReadError;
use read_error::{failed, form, open_required, read_optional};
use route::Serving;
use schema::ir::{self, Api, ModelName, Sha256Digest};
use schema::workflow::{ByRole, Class, Workflow};
use serde_json::{Map, Value, json};
use stdx::Context;

use super::TokenPrices;

mod artifacts;
mod ending;
mod exchange;
pub mod log;
mod payload;
mod read_error;
mod reap;
mod removal;
mod sources;
mod used;
mod writer;

pub use artifacts::{CommandLog, Part, SandboxFiles, SandboxState};
pub use ending::Ending;
pub use payload::reference;
pub use reap::Reaped;
pub use removal::left_nothing;
pub use writer::{Writer, writer};
use writer::{read_record_json, writer_of};

// A build refuses a record of another version instead of misreading it. Until Pumpkin's first
// release the form changes under this version, so an older record may lack what a newer one has.
const RECORD_VERSION: &str = "pumpkin.record/v1";

/// This build of Pumpkin, which `pumpkin --version` prints, and each record names.
///
/// Only a release build names its commit, so that a commit leaves Cargo nothing to rebuild.
pub const BUILD: Build = Build {
    version: env!("CARGO_PKG_VERSION"),
    commit: match option_env!("PUMPKIN_COMMIT") {
        Some(commit) => Some(Commit::parse(commit)),
        None => None,
    },
};

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Build {
    version: &'static str,
    commit: Option<Commit>,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
struct Commit {
    hash: &'static str,
    date: &'static str,
}

impl Commit {
    /// Runs in the compiler, so a commit in another form fails the build.
    const fn parse(commit: &'static str) -> Self {
        assert!(
            commit.len() == 51 && commit.as_bytes()[40] == b' ',
            "PUMPKIN_COMMIT: expected `<40 digits of the hash> <YYYY-MM-DD>`"
        );
        let (hash, date) = commit.split_at(40);
        let (_, date) = date.split_at(1);
        Self { hash, date }
    }
}

impl fmt::Display for Build {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { version, commit } = self;
        let commit = commit.map(|Commit { hash, date }| (hash, date));
        write_build(f, version, commit)
    }
}

fn write_build(
    f: &mut impl fmt::Write,
    version: &str,
    commit: Option<(&str, &str)>,
) -> fmt::Result {
    match commit {
        Some((hash, date)) => write!(f, "{version} ({hash:.9} {date})"),
        None => f.write_str(version),
    }
}

pub struct Active {
    dir: PathBuf,
    _lock: File,
}

/// A new run id: the UTC time `now` as `YYYYMMDD-HHMMSS`, then `-` and eight random lowercase
/// hexadecimal digits, so that ids sort by when they were made.
///
/// Fails if `now` is before the Unix epoch or the system's randomness can't be read.
pub fn new_id(now: SystemTime) -> Result<RunTag, String> {
    UnixTime::of(now)?;
    let stamp = Timestamp::try_from(now).context("the clock reads past what ids can name")?;
    let mut random = [0; 4];
    File::open("/dev/urandom")
        .and_then(|mut urandom| urandom.read_exact(&mut random))
        .context("reading /dev/urandom for the run's id failed")?;
    let id = format!(
        "{}-{:08x}",
        stamp.strftime(STAMP),
        u32::from_be_bytes(random)
    );
    match RunTag::try_from(id.clone()) {
        Ok(tag) => Ok(tag),
        Err(error) => unreachable!(
            "run {id}'s id is no run tag, though it is a UTC time's digits and `-`, then \
             lowercase hexadecimal digits, all of which a run tag allows, and starts with a \
             digit: {error}"
        ),
    }
}

/// The time in an id's first 15 characters.
const STAMP: &str = "%Y%m%d-%H%M%S";

/// When `id` was made, since the Unix epoch, to the second, as [`new_id`] wrote it into the id;
/// `None` if `id` isn't of its form.
pub fn minted(id: &str) -> Option<Duration> {
    let stamp = id.get(..15)?;
    let at = DateTime::strptime(STAMP, stamp).ok()?;
    // `strptime` reads more than `new_id` writes (a sign, fewer digits, a leap second): only a
    // time that writes back as the same characters is one `new_id` wrote.
    (at.strftime(STAMP).to_string() == stamp).then_some(())?;
    let seconds = Offset::UTC.to_timestamp(at).ok()?.as_second();
    Some(Duration::from_secs(u64::try_from(seconds).ok()?))
}

pub fn named<'n, N: AsRef<str>>(names: &'n [N], run: &str, among: &str) -> Result<&'n N, String> {
    if run.is_empty() {
        return Err("the run is empty: name an id, a prefix of one, or a record's path".into());
    }
    if let Some(whole) = names.iter().find(|name| name.as_ref() == run) {
        return Ok(whole);
    }
    let found = names.iter().filter(|name| {
        let name = name.as_ref();
        let random = name.rsplit_once('-').map_or(name, |(_, random)| random);
        name.starts_with(run) || random.starts_with(run)
    });
    let found: Vec<&N> = found.collect();
    let [id] = found.as_slice() else {
        return Err(if found.is_empty() {
            format!(
                "no run {among} matches `{run}`: name an id, a unique prefix of an id or of its \
                 random digits, or a record's path"
            )
        } else {
            let count = found.len();
            let listed: Vec<&str> = found.iter().map(|&name| name.as_ref()).collect();
            let listed = listed.join("\n  ");
            format!("`{run}` matches {count} runs: name one by more of its id\n  {listed}")
        });
    };
    Ok(id)
}

impl<H: crate::Host> crate::Run<'_, H> {
    pub fn dir(&self) -> &Path {
        &self.record.dir
    }
}

impl Active {
    pub fn begin(
        runs: &Path,
        id: &RunTag,
        workflow: &Workflow,
        recorded: crate::Recorded<'_>,
    ) -> Result<Self, String> {
        let active = create(runs, id.as_str(), recorded.args, recorded.operator_args)?;
        replace(
            &active.dir,
            "ir.json",
            ir_json(workflow).as_bytes(),
            Lasts::Written,
        )?;
        sources::write(&active.dir, recorded.sources)?;
        Ok(active)
    }

    pub fn sockets(&self) -> io::Result<carrier::Sockets> {
        carrier::Sockets::create(sockets(&self.dir))
    }

    pub fn providers(
        &self,
        placed: &Placed,
        providers: &ByProvider<&dyn Provider>,
        routes: &ByRole<Vec<Serving>>,
        prices: &BTreeMap<ModelName, TokenPrices>,
    ) -> Result<(), String> {
        let provided = provided(placed, providers, routes, prices);
        write_json(&self.dir, "provider.json", &provided)
    }

    pub fn outcome(
        &self,
        workflow: &Workflow,
        report: log::Report,
        used: impl FnOnce() -> log::DriverUse,
    ) -> Result<decision::Outcome, crate::Stopped> {
        let log::Report { outcome, usage } = report;
        let mut recorded = log::outcome_json(workflow, &outcome);
        if let Some(usage) = usage {
            recorded["usage"] = usage;
        }
        recorded["driver"] = log::driver_json(&used());
        let written = write_json(&self.dir, "outcome.json", &recorded);
        crate::failed_also(outcome, written)
    }
}

fn create(
    runs: &Path,
    id: &str,
    args: &[String],
    operator_args: Option<&[String]>,
) -> Result<Active, String> {
    create_dirs(runs)?;
    // Only the checked path is used from here on: a symlink on `runs` as given may sit in a
    // directory another user may write, who could repoint it once the check is done.
    let runs = &checked(runs)?;
    let partial = runs.join(format!(".{id}.partial"));
    (DirBuilder::new().mode(DIR_MODE))
        .create(&partial)
        .context(partial.display())?;
    let dir = runs.join(id);
    match fill(&partial, &dir, runs, args, operator_args) {
        Ok(lock) => Ok(Active { dir, _lock: lock }),
        // What was made in `partial` is no record, and nothing else would remove it.
        Err(error) => match fs::remove_dir_all(&partial) {
            Ok(()) => Err(error),
            Err(removing) if removing.kind() == io::ErrorKind::NotFound => Err(error),
            Err(removing) => Err(format!(
                "{error}; {} is left: {removing}",
                partial.display()
            )),
        },
    }
}

fn fill(
    partial: &Path,
    dir: &Path,
    runs: &Path,
    args: &[String],
    operator_args: Option<&[String]>,
) -> Result<File, String> {
    let mut record = json!({ "record_version": RECORD_VERSION, "pumpkin": BUILD, "args": args });
    if let Some(args) = operator_args {
        record["operator_args"] = json!(args);
    }
    write_json(partial, "record.json", &record)?;
    let log = partial.join("driver.log");
    File::create(&log).context(log.display())?;
    let pid_path = partial.join("driver.pid");
    let mut pid = File::create(&pid_path).context(pid_path.display())?;
    pid.lock().context(pid_path.display())?;
    writeln!(pid, "{}", std::process::id()).context(pid_path.display())?;
    // Last, so that a record that exists is whole and its `driver.pid` locked. A record directory
    // is never empty, so the rename fails rather than replace one that an id collision names.
    fs::rename(partial, dir).context(dir.display())?;
    sync_dir(runs)?;
    Ok(pid)
}

// With a dot, as a controller may have any other name, and its records are copied to `runs/<name>`.
const PROGRAMS: &str = ".programs";

/// Where the runs recorded in `runs` keep their providers' programs, made if missing.
// Beside the records, and not in a cache, which anybody may clear while a sandbox is left that only
// its program can delete.
pub fn programs(runs: &Path) -> Result<PathBuf, String> {
    create_dirs(runs)?;
    let programs = checked(runs)?.join(PROGRAMS);
    create_dirs(&programs)?;
    Ok(programs)
}

/// A run's record on disk, which only [`Record::reap`] writes and [`Record::remove`] removes. Its
/// methods read the files as they are, which change while the run lives.
#[derive(Debug)]
pub struct Record {
    id: String,
    dir: PathBuf,
    args: Vec<String>,
    operator_args: Option<Vec<String>>,
    other_build: Option<String>,
}

impl Record {
    /// Opens the record in `dir`, whose name is the run's id. Fails if `dir` holds no
    /// `record.json`, or one that isn't this build's `record_version`, which is a
    /// [`ReadError::Form`].
    pub fn open(dir: &Path) -> Result<Self, ReadError> {
        let Some(id) = dir.file_name().and_then(|name| name.to_str()) else {
            return Err(ReadError::Failed(format!(
                "`{}` names no directory: expected the directory of a run's record",
                dir.display()
            )));
        };
        Self::read_in(dir, id)
    }

    fn read_in(dir: &Path, id: &str) -> Result<Self, ReadError> {
        let path = dir.join("record.json");
        let record = read_record_json(dir, &path)?;
        if record["record_version"] != RECORD_VERSION {
            return Err(ReadError::Form(format!(
                "{} holds record_version {}: expected \"{RECORD_VERSION}\", which this \
                 `pumpkin` reads",
                path.display(),
                record["record_version"]
            )));
        }
        let args = serde_json::from_value(record["args"].clone()).map_err(|_| {
            ReadError::Form(format!(
                "{} holds args {}: expected an array of strings, the words that started the run",
                path.display(),
                record["args"]
            ))
        })?;
        let operator_args =
            serde_json::from_value(record["operator_args"].clone()).map_err(|error| {
                ReadError::Form(format!(
                    "{}: invalid operator_args: {error}",
                    path.display()
                ))
            })?;
        let other_build = match writer_of(&path, &record)? {
            Writer::Other(build) => Some(build),
            Writer::This | Writer::Older => None,
        };
        let absolute = std::path::absolute(dir).map_err(|error| {
            ReadError::Failed(format!(
                "the record {} can't be made absolute ({error}): name it by its absolute path",
                dir.display()
            ))
        })?;
        Ok(Self {
            id: id.to_owned(),
            dir: absolute,
            args,
            operator_args,
            other_build,
        })
    }

    pub fn find(runs: &Path, run: &str) -> Result<Self, String> {
        let mut names = Self::names(runs)?;
        // `names` leaves out a record that somebody renamed to what is no id.
        let record = runs.join(run).join("record.json");
        if record.try_exists().context(record.display())? {
            names.push(run.to_owned());
        }
        let id = named(&names, run, &format!("in {}", runs.display()))?;
        Ok(Self::open(&runs.join(id))?)
    }

    /// Opens each record in `runs`, by its id; a directory that holds no `record.json` is
    /// skipped, and one that doesn't open is an error in its place.
    pub fn all(runs: &Path) -> Result<BTreeMap<String, Result<Self, ReadError>>, String> {
        let mut records = BTreeMap::new();
        for name in names(runs)? {
            let dir = runs.join(&name);
            let has = dir.join("record.json").try_exists();
            let record = match has.map_err(failed(dir.display())) {
                Ok(false) => continue,
                Ok(true) => Self::read_in(&dir, &name),
                Err(error) => Err(error),
            };
            records.insert(name, record);
        }
        Ok(records)
    }

    /// Candidate run directories in id order, including runs whose record is incomplete.
    pub fn names(runs: &Path) -> Result<Vec<String>, String> {
        names(runs)
    }

    /// The run's id, which is the name of its directory.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The record's directory, absolute.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The programs of the run's providers, each by its SHA-256.
    pub fn programs(&self) -> PathBuf {
        self.dir.with_file_name(PROGRAMS)
    }

    /// The arguments on the execution host. Reaping needs that host's configuration.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn operator_args(&self) -> Option<&[String]> {
        self.operator_args.as_deref()
    }

    /// The name of the workflow, or `None` if `ir.json` isn't written.
    pub fn task(&self) -> Result<Option<String>, ReadError> {
        let path = self.dir.join("ir.json");
        let Some(bytes) = read_optional(&path)? else {
            return Ok(None);
        };
        let ir: Value = serde_json::from_slice(&bytes).map_err(form(path.display()))?;
        match ir["name"].as_str() {
            Some(name) => Ok(Some(name.to_owned())),
            None => Err(ReadError::Form(format!(
                "{} holds no name: expected a workflow's IR",
                path.display()
            ))),
        }
    }

    /// The workflow's IR, or `None` if `ir.json` isn't written.
    pub fn ir(&self) -> Result<Option<ir::Workflow>, ReadError> {
        log::ir_in(&self.dir)
    }

    /// Where each role is placed, by the role's name, or `None` if `provider.json` isn't written.
    pub fn places(&self) -> Result<Option<BTreeMap<String, Place>>, ReadError> {
        let path = self.dir.join("provider.json");
        let Some(bytes) = read_optional(&path)? else {
            return Ok(None);
        };
        let provided: Value = serde_json::from_slice(&bytes).map_err(form(path.display()))?;
        Ok(Some(log::places(&provided)))
    }

    /// The lines of the run log within `bytes`, each without its newline and with the byte it
    /// starts at; the range begins and ends at lines' ends, as
    /// [`TakenLine::byte`](crate::TakenLine::byte) gives them. Fails if the log can't be read, or
    /// ends before `bytes.end`.
    pub fn log_lines(&self, bytes: Range<u64>) -> Result<Vec<(u64, Vec<u8>)>, String> {
        log::lines(&self.dir, bytes)
    }

    /// What the whole run log says now.
    pub fn progress(&self) -> Result<Readout, ReadError> {
        log::progress(&self.dir)
    }

    /// Model request `number`'s body, rebuilt from the items that the record keeps, as it went
    /// upstream or, if the route refused it, as its client sent it. Fails if the log names no such
    /// request, an item is missing, or the rebuilt body's SHA-256 isn't the one that the log holds.
    pub fn model_request(&self, number: u64) -> Result<Vec<u8>, String> {
        exchange::rebuilt_request(&self.dir, number)
    }

    /// Model request `number`'s body as the record keeps it: apart, as `kept`, the `kept.request`
    /// of the log's `model_answered` line for it, says, or else whole.
    pub fn kept_request(&self, number: u64, kept: &Value) -> Result<KeptRequest, String> {
        exchange::kept_request(&self.dir, number, kept)
    }

    /// The bytes of model request `number`'s response as the record keeps it; while it is in
    /// flight, as far as it has come. Fails if the file can't be read, or is a symbolic link.
    pub fn model_response(&self, number: u64) -> Result<Vec<u8>, String> {
        exchange::kept_response(&self.dir, number)
    }

    /// The JSON text of the kept item whose SHA-256 is `digest`.
    pub fn kept_item(&self, digest: &Sha256Digest) -> Result<Vec<u8>, String> {
        exchange::kept_item(&self.dir, digest)
    }

    /// The build of Pumpkin that made the record, shown as a [`Build`] is, if the record names one
    /// other than [`BUILD`].
    pub fn other_build(&self) -> Option<&str> {
        self.other_build.as_deref()
    }

    /// Waits until the run has ended, or been lost, and returns how: at once if its `outcome.json`
    /// is there. Calls `following` first if the run is live, which is to say that the wait is a
    /// long one.
    pub fn wait(&self, following: impl FnOnce()) -> Result<Ending, String> {
        if let Some(ending) = self.current_ending()? {
            return Ok(ending);
        }
        following();
        let (pid, pid_path) = self.pid_file()?;
        pid.lock_shared().context(pid_path.display())?;
        // The lock is free: the driver wrote its `outcome.json`, if it did, before it let go.
        Ok(ending::read(&self.dir)?.unwrap_or(Ending::Lost))
    }

    /// How the run ended, or was lost, as [`wait`](Self::wait) finds it; `None` while the run is
    /// live. Does not wait.
    pub fn ending(&self) -> Result<Option<Ending>, ReadError> {
        self.current_ending()
    }

    fn current_ending(&self) -> Result<Option<Ending>, ReadError> {
        let (pid, pid_path) = self.pid_file()?;
        // An `outcome.json` is the record's last write, so it decides before the lock does.
        if let Some(ending) = ending::read(&self.dir)? {
            return Ok(Some(ending));
        }
        match pid.try_lock_shared() {
            Ok(()) => Ok(Some(ending::read(&self.dir)?.unwrap_or(Ending::Lost))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(failed(pid_path.display())(error)),
        }
    }

    /// The process ID of the run's driver, or `None` if it has let go of its lock.
    pub fn driver(&self) -> Result<Option<u32>, String> {
        let (pid, path) = self.pid_file()?;
        match pid.try_lock_shared() {
            Ok(()) => return Ok(None),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error).context(path.display()),
        }
        let text = fs::read_to_string(&path).context(path.display())?;
        let read = text.trim().parse();
        read.map(Some).map_err(|error| {
            format!(
                "{} holds `{}`, which is no process ID ({error}): expected the one its driver \
                 wrote",
                path.display(),
                text.trim()
            )
        })
    }

    /// Each role's model route as `provider.json` records it, by the role's name, each entry in the
    /// route's order; a role that the table leaves out has no route. `None` if the record's build
    /// kept no routes, which says nothing of which roles have one.
    pub fn routes(&self) -> Result<Option<BTreeMap<String, Vec<RouteEntry>>>, ReadError> {
        #[derive(serde::Deserialize)]
        struct Provided {
            routes: Option<BTreeMap<String, Vec<Entry>>>,
        }
        #[derive(serde::Deserialize)]
        struct Entry {
            api: Api,
            upstream: String,
            models: BTreeMap<String, Model>,
        }
        #[derive(serde::Deserialize)]
        struct Model {
            upstream_name: String,
        }
        let path = self.dir.join("provider.json");
        let bytes = fs::read(&path).map_err(failed(path.display()))?;
        let Provided { routes } = serde_json::from_slice(&bytes).map_err(form(path.display()))?;
        let entry = |entry: Entry| {
            let Entry {
                api,
                upstream,
                models,
            } = entry;
            let models = models.into_iter();
            let models = models.map(|(model, Model { upstream_name })| (model, upstream_name));
            RouteEntry {
                api,
                upstream,
                models: models.collect(),
            }
        };
        Ok(routes.map(|routes| {
            let routes = routes.into_iter();
            let routes = routes.map(|(role, entries)| (role, entries.into_iter().map(entry)));
            routes
                .map(|(role, entries)| (role, entries.collect()))
                .collect()
        }))
    }

    fn pid_file(&self) -> Result<(File, PathBuf), ReadError> {
        let path = self.dir.join("driver.pid");
        let pid = open_required(&path)?;
        Ok((pid, path))
    }
}

/// A route entry as `provider.json` has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteEntry {
    /// The API that the entry serves.
    pub api: Api,
    /// The deployment's name of the upstream that serves it.
    pub upstream: String,
    /// The name that the upstream takes for each model the entry allows, by the name the route
    /// allows.
    pub models: BTreeMap<String, String>,
}

fn names(runs: &Path) -> Result<Vec<String>, String> {
    let entries = fs::read_dir(runs).map_err(|error| {
        format!(
            "{}: {error}: expected the directory that runs are recorded in, as `--runs` names it",
            runs.display()
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.context(runs.display())?;
        let is_dir = entry.file_type().context(runs.display())?.is_dir();
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if is_dir && name.starts_with(|c: char| c.is_ascii_digit()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn sockets(dir: &Path) -> PathBuf {
    dir.join("sockets")
}

// Never group/world-writable (umask only clears bits), so other users cannot swap sockets below.
const DIR_MODE: u32 = 0o755;

/// `runs` made canonical, if no directory on its path, from the root down, can be written by a user
/// other than this process's, or root, or by a group of more than that user, unless it is sticky,
/// as `/tmp` is: else another user could rename the record, or a directory above it, and put one of
/// their own in its place. Fails naming the first that can, and how to close it.
fn checked(runs: &Path) -> Result<PathBuf, String> {
    let user = effective_uid()?;
    let canonical = fs::canonicalize(runs).context(runs.display())?;
    let ancestors: Vec<&Path> = canonical.ancestors().collect();
    // Read only once a directory writable by its group is met, and then once.
    let mut private = None;
    for dir in ancestors.into_iter().rev() {
        let metadata = fs::metadata(dir).context(dir.display())?;
        let (owner, mode) = (metadata.uid(), metadata.mode());
        if owner != user && owner != 0 {
            return Err(format!(
                "`{}` is owned by uid {owner}: expected a directory owned by this process's user, \
                 uid {user}, or by root",
                dir.display()
            ));
        }
        if mode & 0o1000 != 0 {
            continue;
        }
        let shared = mode & 0o020 != 0 && {
            let private = match private {
                Some(private) => private,
                None => *private.insert(private_group(user)?),
            };
            private != Some(metadata.gid())
        };
        let (writers, chmod) = match (shared, mode & 0o002 != 0) {
            (false, false) => continue,
            (true, false) => ("its group", "g-w"),
            (false, true) => ("others", "o-w"),
            (true, true) => ("its group and others", "g-w,o-w"),
        };
        return Err(format!(
            "`{dir}` is writable by {writers}: expected a directory that only its owner, or a \
             group that holds only this process's user, may write, or a sticky one, as \
             `chmod {chmod} {dir}` makes it",
            dir = dir.display()
        ));
    }
    Ok(canonical)
}

const STATUS: &str = "/proc/self/status";

fn effective_uid() -> Result<u32, String> {
    let status = fs::read_to_string(STATUS).context(STATUS)?;
    (status.lines())
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|uids| uids.split_whitespace().nth(1)?.parse().ok())
        .ok_or_else(|| {
            format!(
                "{STATUS} gives no effective uid: expected a line `Uid: <real> <effective> \
                 <saved> <filesystem>`, as Linux writes it"
            )
        })
}

const PASSWD: &str = "/etc/passwd";

const GROUP: &str = "/etc/group";

/// The primary group of `user`, if no one else is in it, so that it is as private as the user. A
/// user or a group that `/etc/passwd` and `/etc/group` don't list, as one that only a network
/// database holds, has none, and a member that only such a database adds goes unseen.
fn private_group(user: u32) -> Result<Option<u32>, String> {
    let passwd = fs::read_to_string(PASSWD).context(PASSWD)?;
    let group = fs::read_to_string(GROUP).context(GROUP)?;
    let users: Vec<(&str, u32, Option<u32>)> = entries(&passwd)
        .map(|(name, uid, mut rest)| (name, uid, rest.next().and_then(|gid| gid.parse().ok())))
        .collect();
    let Some(&(name, _, Some(gid))) = users.iter().find(|&&(_, uid, _)| uid == user) else {
        return Ok(None);
    };
    let others = (users.iter()).any(|&(_, uid, primary)| uid != user && primary == Some(gid));
    let groups: Vec<&str> = entries(&group)
        .filter(|&(_, id, _)| id == gid)
        .map(|(_, _, mut rest)| rest.next().unwrap_or(""))
        .collect();
    let alone = !groups.is_empty()
        && (groups.iter().flat_map(|members| members.split(',')))
            .all(|member| member.is_empty() || member == name);
    Ok((alone && !others).then_some(gid))
}

fn entries(file: &str) -> impl Iterator<Item = (&str, u32, std::str::Split<'_, char>)> {
    file.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let id = fields.nth(1)?.parse().ok()?;
        Some((name, id, fields))
    })
}

/// The content of `provider.json`: what each provider declared (`report`, `classes`), each role's
/// place, and each role's route, with the prices that the machine's configuration gave.
fn provided(
    placed: &Placed,
    providers: &ByProvider<&dyn Provider>,
    routes: &ByRole<Vec<Serving>>,
    prices: &BTreeMap<ModelName, TokenPrices>,
) -> Value {
    let declared = (providers.iter())
        .map(|(name, provider)| {
            let Ready { report, classes } = provider.ready();
            let classes = (classes.iter()).map(|(name, class)| {
                let Class {
                    offers: _,
                    startup_seconds,
                    usd_per_hour,
                } = class;
                let mut class = json!({ "startup_seconds": startup_seconds });
                if let Some(price) = usd_per_hour {
                    class["usd_per_hour"] = json!(price);
                }
                (name.to_string(), class)
            });
            let declared = json!({ "report": report, "classes": classes.collect::<Map<_, _>>() });
            (name.to_string(), declared)
        })
        .collect::<Map<_, _>>();
    let workflow = placed.workflow();
    let roles = workflow.roles().map(|(role, sandbox)| {
        let Placement {
            provider,
            class,
            startup: _,
        } = placed.placement(role);
        let at = json!({ "provider": provider, "class": class });
        (sandbox.name.to_string(), at)
    });
    // Names alone: the upstream's URL and key are the deployment's, and stay out of the record.
    let entry = |serving: &Serving| {
        let models = serving
            .models
            .iter()
            .map(|(model, upstream_name)| {
                let mut served = json!({ "upstream_name": upstream_name });
                if let Some(price) = prices.get(model) {
                    served["usd_per_mtok"] = json!(price);
                }
                (model.to_string(), served)
            })
            .collect::<Map<_, _>>();
        let mut entry = json!({ "api": serving.api, "upstream": serving.name, "models": models });
        if serving.read_idle != route::ReadIdle::default() {
            entry["idle_read_timeout_seconds"] = json!(serving.read_idle);
        }
        entry
    };
    let served = workflow.roles().filter_map(|(role, sandbox)| {
        let servings = routes.get(role);
        let entries: Vec<Value> = servings.iter().map(entry).collect();
        (!entries.is_empty()).then(|| (sandbox.name.to_string(), Value::Array(entries)))
    });
    json!({
        "providers": declared,
        "roles": roles.collect::<Map<_, _>>(),
        "routes": served.collect::<Map<_, _>>(),
    })
}

/// The workflow's IR as a run's `ir.json` holds it: the IR's one encoding as text.
fn ir_json(workflow: &Workflow) -> String {
    // Not through a `Value`, which sorts an object's keys, so that the text keeps the IR's order.
    let Ok(ir) = serde_json::to_string_pretty(workflow.ir()) else {
        unreachable!("the IR's maps are keyed by strings, which JSON can hold");
    };
    format!("{ir}\n")
}

/// Writes `dir/name`, one of the files that a reap reads, as `value`, so that it lasts through a
/// crash of the machine.
fn write_json(dir: &Path, name: &str, value: &Value) -> Result<(), String> {
    replace(dir, name, format!("{value:#}\n").as_bytes(), Lasts::Synced)
}

/// Whether a file of the record lasts through a crash of the machine. A reap of a run that a crash
/// cut short reads `record.json`, `provider.json`, each `sandbox.json`, `outcome.json` and
/// `reaps.jsonl` to sweep its sandboxes, so each is `Synced`, with the directory that holds it. The
/// rest is best effort: a crash may cut it short or leave it empty.
#[derive(Clone, Copy)]
enum Lasts {
    Written,
    Synced,
}

/// Makes `dir/name` hold `bytes`, written aside and then renamed over it, so that a reader finds
/// the file as it was or as it is, never a part. If `lasts` says so, the file is synced before the
/// rename and the directory after it.
fn replace(dir: &Path, name: &str, bytes: &[u8], lasts: Lasts) -> Result<(), String> {
    let temporary = dir.join(format!(".{name}.partial"));
    let path = dir.join(name);
    let written = File::create(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        match lasts {
            Lasts::Written => Ok(()),
            Lasts::Synced => file.sync_all(),
        }
    });
    let renamed = (written.context(temporary.display()))
        .and_then(|()| fs::rename(&temporary, &path).context(path.display()));
    if let Err(error) = renamed {
        // A temporary file that wasn't renamed holds nothing the record needs.
        return match fs::remove_file(&temporary) {
            Ok(()) => Err(error),
            Err(removing) if removing.kind() == io::ErrorKind::NotFound => Err(error),
            Err(removing) => Err(format!(
                "{error}; {} is left: {removing}",
                temporary.display()
            )),
        };
    }
    match lasts {
        Lasts::Written => Ok(()),
        Lasts::Synced => sync_dir(dir),
    }
}

/// Creates `dir` and its missing ancestors, and syncs the directory that gains each.
fn create_dirs(dir: &Path) -> Result<(), String> {
    let missing: Vec<&Path> = (dir.ancestors())
        .take_while(|path| !path.is_empty() && !path.exists())
        .collect();
    (DirBuilder::new().recursive(true).mode(DIR_MODE))
        .create(dir)
        .context(dir.display())?;
    for made in missing.into_iter().rev() {
        // The parent of a relative path's first component is the empty path: the current directory.
        let parent = made.parent().filter(|parent| !parent.is_empty());
        sync_dir(parent.unwrap_or(Path::new(".")))?;
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .context(dir.display())
}

/// The record's `payloads/`, where each accepted payload is kept under the digest of its bytes.
pub struct Payloads {
    dir: PathBuf,
}

impl Payloads {
    pub fn create(record: &Active) -> Result<Self, String> {
        let dir = record.dir.join("payloads");
        fs::create_dir(&dir).context(dir.display())?;
        Ok(Self { dir })
    }

    /// Keeps `bytes`, whose reference is `payload`, unless a payload of that digest is kept
    /// already: a file has a digest's name only once it holds all of its bytes.
    pub fn store(&self, bytes: &[u8], payload: &PayloadRef) -> Result<(), String> {
        let path = self.path(&payload.digest);
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                replace(&self.dir, payload.digest.hex(), bytes, Lasts::Written)
            }
            Err(error) => Err(error).context(path.display()),
        }
    }

    pub fn stored(&self, payload: &PayloadRef) -> Stored {
        Stored {
            path: self.path(&payload.digest),
            reference: payload.clone(),
        }
    }

    fn path(&self, digest: &Sha256Digest) -> PathBuf {
        self.dir.join(digest.hex())
    }
}

pub struct Stored {
    path: PathBuf,
    pub reference: PayloadRef,
}

impl Stored {
    /// The payload's bytes. Fails if the file's size or digest isn't the reference's.
    pub fn read(&self) -> Result<Vec<u8>, String> {
        let bytes = fs::read(&self.path).context(self.path.display())?;
        let read = reference(&bytes);
        if read != self.reference {
            let (PayloadRef { size, digest }, expected) = (read, &self.reference);
            return Err(format!(
                "{} holds {size} bytes of digest {}: expected the payload's {} bytes of digest {}",
                self.path.display(),
                digest.as_str(),
                expected.size,
                expected.digest.as_str()
            ));
        }
        Ok(bytes)
    }
}
