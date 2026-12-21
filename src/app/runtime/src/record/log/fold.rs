//! Follow a growing log or read it once. Leave an unfinished line for the next read.

use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read as _, Seek, SeekFrom};
use std::ops::Range;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};
use stdx::Context;

use super::Cursor;
use super::logged::{self, Line};
use super::progress::{Reading, Readout, Unread, json_file, readout};
use super::roles::Roles;
use crate::Record;
use crate::record::read_error::{ReadError, failed};

fn records(dir: &Path, mut take: impl FnMut(Line)) -> Result<Option<Vec<Unread>>, String> {
    let path = dir.join("log.jsonl");
    let Some(log) = open(&path)? else {
        return Ok(None);
    };
    let mut unread = Vec::new();
    take_lines(
        log,
        &path,
        &mut Cursor::default(),
        &mut unread,
        |_, record| {
            if let Some(record) = record {
                take(record);
            }
        },
    )?;
    Ok(Some(unread))
}

/// The number of the final call's job, from the log in `dir`. Fails if the log is missing, or
/// holds no start of the final call, naming the parts it couldn't read.
pub fn final_call(dir: &Path) -> Result<u64, String> {
    let mut job = None;
    let unread = records(dir, |line| {
        let started = line.actions.iter().find_map(logged::Action::final_call);
        job = job.or(started);
    })?;
    let path = dir.join("log.jsonl");
    match (unread, job) {
        (_, Some(job)) => Ok(job),
        (None, None) => Err(format!(
            "{} doesn't exist: expected a run's log",
            path.display()
        )),
        (Some(unread), None) => {
            let mut error = format!(
                "{} names no final call: expected a `start_final_call`",
                path.display()
            );
            if let Some(first) = unread.first() {
                let _ = write!(
                    error,
                    ", among the parts that this pumpkin can read; {} of its parts can't be read, \
                     the first at {first}",
                    unread.len(),
                );
            }
            Err(error)
        }
    }
}

fn open(path: &Path) -> Result<Option<File>, ReadError> {
    match File::open(path) {
        Ok(log) => Ok(Some(log)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(path.display())(error)),
    }
}

fn take_lines(
    log: File,
    path: &Path,
    cursor: &mut Cursor,
    unread: &mut Vec<Unread>,
    mut take: impl FnMut(TakenLine<'_>, Option<Line>),
) -> Result<(), ReadError> {
    let mut log = BufReader::new(log);
    log.seek(SeekFrom::Start(cursor.size))
        .map_err(failed(path.display()))?;
    let mut line = Vec::new();
    while let Some(whole) = next_line(&mut log, &mut line).map_err(failed(path.display()))? {
        let byte = cursor.size;
        cursor.size += whole.len() as u64 + 1;
        cursor.lines += 1;
        let record = Line::read(whole, cursor.lines, unread);
        take(TakenLine { byte, bytes: whole }, record);
    }
    Ok(())
}

fn next_line<'a>(reader: &mut impl BufRead, line: &'a mut Vec<u8>) -> io::Result<Option<&'a [u8]>> {
    line.clear();
    reader.read_until(b'\n', line)?;
    Ok(line.strip_suffix(b"\n"))
}

pub fn kept_request(record: &Path, number: u64) -> Result<Map<String, Value>, String> {
    #[derive(Deserialize)]
    struct Entry {
        event: Event,
    }
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Event {
        ModelAnswered { request: u64, kept: Kept },
    }
    #[derive(Deserialize)]
    struct Kept {
        request: Map<String, Value>,
    }

    let log = record.join("log.jsonl");
    let mut reader = BufReader::new(File::open(&log).context(log.display())?);
    let mut line = Vec::new();
    while let Some(bytes) = next_line(&mut reader, &mut line).context(log.display())? {
        if let Ok(Entry {
            event: Event::ModelAnswered { request, kept },
        }) = serde_json::from_slice(bytes)
            && request == number
        {
            return Ok(kept.request);
        }
    }
    Err(format!("the run log names no kept model request {number}"))
}

/// The lines of the log in `dir` within `bytes`, each without its newline and with the byte it
/// starts at. The range must begin and end at lines' ends, as `TakenLine::byte` and the length of
/// what a fold took give them; a last line without a newline is returned as it is.
pub fn lines(dir: &Path, bytes: Range<u64>) -> Result<Vec<(u64, Vec<u8>)>, String> {
    let path = dir.join("log.jsonl");
    let size = usize::try_from(bytes.end.saturating_sub(bytes.start)).map_err(|_| {
        format!(
            "{}: {bytes:?} is past what this machine can hold",
            path.display()
        )
    })?;
    let mut read = vec![0; size];
    let mut log = File::open(&path).context(path.display())?;
    log.seek(SeekFrom::Start(bytes.start))
        .and_then(|_| log.read_exact(&mut read))
        .context(path.display())?;
    let mut byte = bytes.start;
    let lines = read.split_inclusive(|&byte| byte == b'\n').map(|line| {
        let start = byte;
        byte += line.len() as u64;
        (start, line.trim_suffix(b"\n").to_vec())
    });
    Ok(lines.collect())
}

impl Record {
    /// Start reading the run log incrementally from its first line.
    pub fn fold(&self) -> LogFold {
        LogFold::new(self.dir())
    }
}

pub fn progress(dir: &Path) -> Result<Readout, ReadError> {
    let mut fold = LogFold::new(dir);
    let None = fold.take()? else {
        unreachable!("a fold that has taken nothing never starts over");
    };
    let LogFold {
        dir,
        roles,
        reading,
        unread,
        file: _,
        taken: _,
    } = fold;
    readout(&dir, roles.as_ref(), reading, unread)
}

/// An incremental reader of one run's log. If the log disappears, shrinks
/// or is replaced, the reader starts over.
pub struct LogFold {
    dir: PathBuf,
    roles: Option<Roles>,
    reading: Reading,
    unread: Vec<Unread>,
    file: Option<(u64, u64)>,
    taken: Cursor,
}

/// A whole line of the log, as a fold took it.
#[derive(Clone, Copy, Debug)]
pub struct TakenLine<'l> {
    /// The byte of the log where the line starts.
    pub byte: u64,
    /// The line, without its newline, though it may not be JSON or not a line's shape.
    pub bytes: &'l [u8],
}

/// The reader discarded its previous results. Callers must discard theirs too.
#[derive(Debug)]
pub struct StartedOver {
    taken: u64,
    found: Found,
}

#[derive(Debug)]
enum Found {
    Gone,
    Shorter(u64),
    Other,
}

impl fmt::Display for StartedOver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { taken, found } = self;
        match found {
            Found::Gone => write!(
                f,
                "its log is gone, after {taken} bytes were read of it: reading the next log \
                 there from its start"
            ),
            Found::Shorter(size) => write!(
                f,
                "its log is {size} bytes, shorter than the {taken} bytes read of it before: \
                 reading it again from its start"
            ),
            Found::Other => write!(
                f,
                "its log is another file than the one {taken} bytes were read of before: \
                 reading it from its start"
            ),
        }
    }
}

impl LogFold {
    fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            roles: None,
            reading: Reading::default(),
            unread: Vec::new(),
            file: None,
            taken: Cursor::default(),
        }
    }

    /// Read complete lines appended since the last call. Missing logs are empty.
    /// A read error leaves the reader past the lines it already consumed.
    pub fn take(&mut self) -> Result<Option<StartedOver>, ReadError> {
        self.take_each(|_| {})
    }

    /// Visit each complete line, including those that could not be decoded.
    /// On restart, the callbacks describe the new log. Discard any results
    /// derived from the previous log.
    pub fn take_each(
        &mut self,
        mut each: impl FnMut(TakenLine<'_>),
    ) -> Result<Option<StartedOver>, ReadError> {
        let path = self.dir.join("log.jsonl");
        let log = open(&path)?;
        let found = match &log {
            Some(log) => {
                let meta = log.metadata().map_err(failed(path.display()))?;
                Some(((meta.dev(), meta.ino()), meta.len()))
            }
            None => None,
        };
        let taken = self.taken.size;
        let started_over = if taken == 0 {
            None
        } else {
            match found {
                None => Some(Found::Gone),
                Some((file, _)) if self.file != Some(file) => Some(Found::Other),
                Some((_, size)) => (size < taken).then_some(Found::Shorter(size)),
            }
        }
        .map(|found| StartedOver { taken, found });
        if started_over.is_some() {
            *self = Self::new(&self.dir);
        }
        let (Some(log), Some((file, _))) = (log, found) else {
            return Ok(started_over);
        };
        self.file = Some(file);
        // The run fixes its roles and providers before it creates the log.
        let roles = if let Some(roles) = self.roles.take() {
            roles
        } else {
            let ir = super::roles::ir_in(&self.dir)?;
            let provided = json_file(&self.dir.join("provider.json"))?;
            Roles::of(ir.as_ref(), &provided)
        };
        let roles = self.roles.insert(roles);
        let reading = &mut self.reading;
        take_lines(
            log,
            &path,
            &mut self.taken,
            &mut self.unread,
            |taken, line| {
                if let Some(line) = line {
                    reading.take(&line, roles);
                }
                each(taken);
            },
        )?;
        Ok(started_over)
    }

    /// How many bytes of the log the fold has taken: the byte where the next line it takes starts.
    pub fn taken(&self) -> u64 {
        self.taken.size
    }

    /// What the lines taken say, as reading the whole log would, with what the record says now of
    /// each sandbox that they name. Fails if a sandbox's `sandbox.json` can't be read, or isn't
    /// JSON.
    pub fn readout(&self) -> Result<Readout, ReadError> {
        readout(
            &self.dir,
            self.roles.as_ref(),
            self.reading.clone(),
            self.unread.clone(),
        )
    }
}
