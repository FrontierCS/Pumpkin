use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, thread};

use host::{UserPasswd, command, run};
use jobs::{JOBS, UNIT_PREFIX};
use rustix::process::Signal;
use schema::words::counted;
use stdx::Context as _;
use voice::{Exit, say};

use crate::job::DrainStatus;

const POLL: Duration = Duration::from_secs(2);
const SLEEP_SLICE: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
enum JobState {
    Active,
    Activating,
    Deactivating,
    Runtime,
    Other(String),
}

impl JobState {
    fn from_systemd(state: &str) -> Self {
        match state {
            "active" => Self::Active,
            "activating" => Self::Activating,
            "deactivating" => Self::Deactivating,
            other => Self::Other(other.to_owned()),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Active => "active",
            Self::Activating => "activating",
            Self::Deactivating => "deactivating",
            Self::Runtime => "runtime",
            Self::Other(other) => other,
        }
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveJob {
    id: String,
    member: Option<String>,
    state: JobState,
    release: Option<String>,
    envelope: Option<String>,
}

pub fn active(wait: bool) -> Result<Exit, String> {
    if !rustix::process::geteuid().is_root() {
        return Err(
            "this `pumpkin-admin active` doesn't run as root: run it as root, as with sudo"
                .to_owned(),
        );
    }
    let Some(passwd) = host::user_passwd()? else {
        return Ok(Exit::Success);
    };
    if !wait {
        let jobs = collect(&passwd)?;
        if !jobs.is_empty() {
            voice::print(format_table(&jobs).as_bytes()).context("printing active jobs failed")?;
        }
        return Ok(Exit::Success);
    }
    wait_until_empty(&passwd)
}

fn wait_until_empty(passwd: &UserPasswd) -> Result<Exit, String> {
    stdx::signal::catch(&[Signal::INT, Signal::TERM])
        .context("setting the handlers of SIGINT and SIGTERM failed")?;
    let mut previous: Option<Vec<ActiveJob>> = None;
    loop {
        let jobs = match collect(passwd) {
            Ok(jobs) => jobs,
            Err(_) if stdx::signal::caught().is_some() => {
                say("detached; active jobs keep running");
                return Ok(Exit::Failure);
            }
            Err(error) => return Err(error),
        };
        if stdx::signal::caught().is_some() {
            say("detached; active jobs keep running");
            return Ok(Exit::Failure);
        }
        if jobs.is_empty() {
            if previous.is_some() {
                say("no active jobs remain");
            }
            return Ok(Exit::Success);
        }
        if previous.is_none()
            && matches!(
                crate::job::drain_status(&aws_host::HOST.settings),
                Some(DrainStatus {
                    drain: Ok(None),
                    ..
                })
            )
        {
            say(
                "the controller is not draining: new jobs may start while waiting; set \
                 `drain = {}` first",
            );
        }
        if stdx::signal::caught().is_some() {
            say("detached; active jobs keep running");
            return Ok(Exit::Failure);
        }
        report_changes(previous.as_deref(), &jobs)?;
        previous = Some(jobs);
        if interrupted_sleep(POLL) {
            say("detached; active jobs keep running");
            return Ok(Exit::Failure);
        }
    }
}

fn report_changes(previous: Option<&[ActiveJob]>, current: &[ActiveJob]) -> Result<(), String> {
    match previous {
        None => {
            voice::print(format_table(current).as_bytes())
                .context("printing active jobs failed")?;
            say(format_args!(
                "waiting for {} to finish (Ctrl-C detaches without stopping them)",
                counted(current.len(), "active job")
            ));
        }
        Some(prev) if prev != current => {
            let prev_map: BTreeMap<&str, &JobState> = prev
                .iter()
                .map(|job| (job.id.as_str(), &job.state))
                .collect();
            let curr_map: BTreeMap<&str, &JobState> = current
                .iter()
                .map(|job| (job.id.as_str(), &job.state))
                .collect();
            for id in prev_map.keys() {
                if !curr_map.contains_key(id) {
                    say(format_args!("job {id} ended"));
                }
            }
            for job in current {
                match prev_map.get(job.id.as_str()) {
                    None => say(format_args!(
                        "job {} started ({}, {}, {})",
                        job.id,
                        display_field(job.member.as_deref()),
                        job.state,
                        display_field(job.release.as_deref()),
                    )),
                    Some(&old) if old != &job.state => {
                        say(format_args!("job {} is now {}", job.id, job.state));
                    }
                    Some(_) => {}
                }
            }
            say(format_args!(
                "{} remaining",
                counted(current.len(), "active job")
            ));
        }
        Some(_) => {}
    }
    Ok(())
}

fn interrupted_sleep(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if stdx::signal::caught().is_some() {
            return true;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        thread::sleep(remaining.min(SLEEP_SLICE));
    }
}

fn collect(passwd: &UserPasswd) -> Result<Vec<ActiveJob>, String> {
    let runtime_jobs = jobs::runtime_jobs_for(passwd.uid);
    let runtime_ids = jobs::ids(&runtime_jobs)?;
    let mut states = systemd_job_states(passwd)?;
    for id in runtime_ids {
        states.entry(id).or_insert(JobState::Runtime);
    }
    let jobs_dir = passwd.home.join(JOBS);
    let jobs = states
        .into_iter()
        .map(|(id, state)| {
            let dir = jobs_dir.join(&id);
            ActiveJob {
                id,
                member: read_field(&dir.join("member")),
                state,
                release: read_field(&dir.join("release")),
                envelope: read_field(&dir.join("envelope")),
            }
        })
        .collect();
    Ok(jobs)
}

fn systemd_job_states(passwd: &UserPasswd) -> Result<BTreeMap<String, JobState>, String> {
    let runtime_dir = jobs::runtime_dir_for(passwd.uid);
    let socket = runtime_dir.join("systemd/private");
    if !socket.try_exists().context(socket.display())? {
        return Ok(BTreeMap::new());
    }
    let pattern = format!("{UNIT_PREFIX}*");
    let args = [
        "--user",
        "list-units",
        "--type=service",
        "--state=active,activating,deactivating",
        "--no-legend",
        "--plain",
        &pattern,
    ];
    let mut cmd = command("systemctl", &args);
    cmd.uid(passwd.uid).gid(passwd.gid);
    #[expect(
        clippy::disallowed_methods,
        reason = "`systemctl --user` finds the user's manager by it alone"
    )]
    cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
    let listed = run(cmd).map_err(|failure| failure.to_string())?;
    let stdout = process::printed(listed)?;
    Ok(parse_units(&stdout))
}

fn parse_units(stdout: &str) -> BTreeMap<String, JobState> {
    let mut states = BTreeMap::new();
    for line in stdout.lines() {
        let mut fields = line.split_whitespace();
        let (Some(unit), Some(_load), Some(active)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if let Some(id) = unit
            .strip_prefix(UNIT_PREFIX)
            .map(|rest| rest.trim_suffix(".service"))
            .filter(|id| !id.is_empty())
        {
            states.insert(id.to_owned(), JobState::from_systemd(active));
        }
    }
    states
}

fn read_field(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.lines().next().map(|line| line.trim().to_owned()))
        .filter(|value| !value.is_empty())
}

fn display_field(value: Option<&str>) -> &str {
    value.unwrap_or("-")
}

fn format_table(jobs: &[ActiveJob]) -> String {
    let id_w = jobs.iter().map(|j| j.id.len()).max().unwrap_or(0);
    let member_w = jobs
        .iter()
        .map(|j| display_field(j.member.as_deref()).len())
        .max()
        .unwrap_or(0);
    let state_w = jobs
        .iter()
        .map(|j| j.state.as_str().len())
        .max()
        .unwrap_or(0);
    let release_w = jobs
        .iter()
        .map(|j| display_field(j.release.as_deref()).len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for job in jobs {
        let _ = writeln!(
            out,
            "{:<id_w$}  {:<member_w$}  {:<state_w$}  {:<release_w$}  {}",
            job.id,
            display_field(job.member.as_deref()),
            job.state,
            display_field(job.release.as_deref()),
            display_field(job.envelope.as_deref()),
        );
    }
    out
}
