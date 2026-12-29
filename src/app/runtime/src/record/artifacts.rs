use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gateway::Session;
use provider::{Found, SandboxId, UnixTime};
use schema::ir::{AbsolutePath, Name};
use schema::sandbox::op::{self, OUTPUT_TAIL_BYTES};
use schema::sandbox::tree::Limits;
use schema::sandbox::{
    Entry, PUMPKIN_BYTES, RESULT_MAX_BYTES, RelativePath, command_stderr, log_dir, out_dir,
    pumpkin_dir,
};
use schema::workflow::Workflow;
use serde_json::json;
use stdx::Context;

use super::{Active, Record};
use crate::Clock;
use crate::log::nanos;
use crate::sandbox::Which;

mod transfer;

/// The most entries, files and directories, that the host collects from a sandbox in one tree.
const ENTRIES: u64 = 100_000;

// An asset holds no more files than the host collects from a sandbox in one tree.
const _: () = assert!(ENTRIES >= schema::ir::MAX_ASSET_FILES as u64);

// What a sandbox's `/pumpkin` holds at most: anything collected from below it fits.
const PUMPKIN: Limits = Limits {
    bytes: PUMPKIN_BYTES,
    entries: ENTRIES,
};

/// What a body gets from its target: one file, of at most [`RESULT_MAX_BYTES`].
const GOT: Limits = Limits {
    bytes: RESULT_MAX_BYTES,
    entries: 1,
};

pub struct SandboxFiles {
    dir: PathBuf,
    gets: u64,
}

#[derive(Clone, Copy)]
pub enum SandboxState<'a> {
    /// Until when something may come of its create, whatever becomes of the driver.
    Starting(UnixTime),
    Created,
    Deleted(&'a Found),
    Undeleted,
}

impl Active {
    pub fn sandbox(&self, which: Which, workflow: &Workflow) -> SandboxFiles {
        let below = match which {
            Which::Agent(agent) => {
                format!("agents/{}", workflow.sandbox(agent.role()).name)
            }
            Which::Shared(target) => format!("shared/{}", workflow.sandbox(target.role()).name),
            Which::Call(job, ..) => format!("jobs/{}", job.0),
            Which::Lease(lease, ..) => format!("leases/{}", lease.0),
        };
        SandboxFiles {
            dir: self.dir.join(below),
            gets: 0,
        }
    }
}

pub enum Part {
    Out,
    Log,
}

impl Part {
    pub fn path(&self) -> RelativePath {
        match self {
            Self::Out => out_dir(),
            Self::Log => log_dir(),
        }
    }
}

impl SandboxFiles {
    pub fn create(&self) -> Result<(), String> {
        if let Some(parent) = self.dir.parent() {
            fs::create_dir_all(parent).context(parent.display())?;
        }
        fs::create_dir(&self.dir).context(self.dir.display())
    }

    pub fn report(
        &self,
        provider: &Name,
        id: &SandboxId,
        state: SandboxState<'_>,
    ) -> Result<(), String> {
        let dir = &self.dir;
        let mut sandbox = json!({ "provider": provider, "id": id.as_str() });
        match state {
            SandboxState::Starting(until) => {
                sandbox["starting_until_unix_ns"] = json!(nanos(until.since_epoch()));
            }
            SandboxState::Created => {}
            SandboxState::Deleted(found) => {
                sandbox["delete"] = match found {
                    Found::Unsaid => json!({ "state": "deleted" }),
                    Found::Nothing => json!({ "state": "deleted", "found": null }),
                    Found::Something(state) => json!({ "state": "deleted", "found": state }),
                };
            }
            SandboxState::Undeleted => sandbox["delete"] = json!({ "state": "failed" }),
        }
        fs::create_dir_all(dir).context(dir.display())?;
        super::write_json(dir, "sandbox.json", &sandbox)
    }

    pub fn collect_part(
        &self,
        session: &mut Session<impl Clock>,
        part: &Part,
        by: Duration,
    ) -> Result<Vec<Entry>, String> {
        let path = part.path();
        collect(session, &path, &self.dir.join(path.as_str()), by)
    }

    pub fn begin_lease_log(&self) -> io::Result<()> {
        fs::create_dir(self.dir.join(log_dir().as_str()))
    }

    pub fn job_command(&self, number: u64) -> Result<CommandLog, String> {
        let logs = self.dir.join(log_dir().as_str());
        fs::create_dir_all(&logs).context(logs.display())?;
        Ok(command_log(&logs, number))
    }

    pub fn lease_command(&self, number: u64) -> CommandLog {
        let logs = self.dir.join(log_dir().as_str());
        command_log(&logs, number)
    }

    pub fn get<'a>(&mut self, path: &'a AbsolutePath) -> Result<Download<'a>, String> {
        let Some((_, name)) = path.split_last() else {
            return Err("`/` is the sandbox's root: name a file's path".to_owned());
        };
        self.gets += 1;
        let gets = self.dir.join("got");
        fs::create_dir_all(&gets).context(gets.display())?;
        Ok(Download {
            path,
            name,
            dir: gets.join(self.gets.to_string()),
        })
    }
}

impl Record {
    pub fn agent_stderr(&self, agent: &str) -> Option<(String, String)> {
        let path = format!("agents/{agent}/{}", command_stderr());
        let written = tail(&self.dir.join(&path)).ok()?;
        let last = written.trim_end().lines().next_back()?;
        Some((path, last.to_owned()))
    }
}

pub struct Download<'a> {
    path: &'a AbsolutePath,
    name: RelativePath,
    dir: PathBuf,
}

impl Download<'_> {
    pub fn collect(&self, session: &mut Session<impl Clock>, by: Duration) -> Result<(), String> {
        session
            .collect(self.path, &self.dir, GOT, by)
            .context(format_args!("getting {} failed", self.path))
            .map(drop)
    }

    pub fn read(self) -> Result<Vec<u8>, String> {
        fs::read(self.dir.join(self.name.as_str()))
            .context(format_args!("getting {} failed", self.path))
    }
}

pub struct CommandLog {
    dir: PathBuf,
    number: u64,
}

fn command_log(logs: &Path, number: u64) -> CommandLog {
    CommandLog {
        dir: logs.join(number.to_string()),
        number,
    }
}

impl CommandLog {
    pub fn collect(
        &self,
        session: &mut Session<impl Clock>,
        from: &RelativePath,
        by: Duration,
    ) -> Result<(), String> {
        collect(session, from, &self.dir, by).map(drop)
    }

    pub fn stdout(&self) -> Result<Vec<u8>, String> {
        let command = self.number;
        let stdout = self.dir.join("command.stdout");
        let file = fs::File::open(&stdout).context(stdout.display())?;
        let mut bytes = Vec::new();
        file.take(RESULT_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .context(format_args!("reading command {command}'s stdout failed"))?;
        if bytes.len() as u64 > RESULT_MAX_BYTES {
            return Err(format!(
                "command {command}'s stdout exceeds the capture limit of {RESULT_MAX_BYTES} bytes"
            ));
        }
        Ok(bytes)
    }

    pub fn tails(&self, required: bool, note: impl Fn(String)) -> Result<(String, String), String> {
        let tail = |name: &str| {
            let path = self.dir.join(name);
            match tail(&path) {
                Ok(text) => Ok(text),
                Err(error) if !required && error.kind() == io::ErrorKind::NotFound => {
                    Ok(String::new())
                }
                Err(error) => {
                    let reason = format!("{} can't be read: {error}", path.display());
                    if required {
                        return Err(reason);
                    }
                    note(reason);
                    Ok(String::new())
                }
            }
        };
        Ok((tail("command.stdout")?, tail("command.stderr")?))
    }
}

fn tail(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let most = OUTPUT_TAIL_BYTES as u64;
    file.seek(SeekFrom::Start(size.saturating_sub(most)))?;
    let mut bytes = Vec::with_capacity(OUTPUT_TAIL_BYTES);
    file.take(most).read_to_end(&mut bytes)?;
    Ok(op::output_tail(&bytes))
}

fn collect(
    session: &mut Session<impl Clock>,
    dir: &RelativePath,
    into: &Path,
    by: Duration,
) -> Result<Vec<Entry>, String> {
    let from = pumpkin_dir().join(dir);
    session
        .collect(&from, into, PUMPKIN, by)
        .context(format_args!("collecting {from} failed"))
}
