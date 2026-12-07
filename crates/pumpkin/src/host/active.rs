//! Lists active jobs on the controller (`pumpkin-admin active [--wait]`), combining
//! `/run/user/<uid>/pumpkin/<id>` with active, activating, and deactivating systemd job units.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rustix::process::Signal;
use stdx::Context as _;

use super::{UserPasswd, command, run};
use crate::cli::Exit;
use crate::job::{JOBS, UNIT_PREFIX};
use crate::{counted, say};

const POLL: Duration = Duration::from_secs(2);
const SLEEP_SLICE: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveJob {
    id: String,
    member: String,
    state: String,
    release: String,
    envelope: String,
}

/// Lists active controller jobs, or polls until none remain when `wait` is set.
pub(crate) fn active(wait: bool) -> Result<Exit, String> {
    if !rustix::process::geteuid().is_root() {
        return Err(
            "this `pumpkin-admin active` doesn't run as root: run it as root, as with sudo"
                .to_owned(),
        );
    }
    let Some(passwd) = super::user_passwd()? else {
        return Ok(Exit::Success);
    };
    if !wait {
        let jobs = collect(&passwd)?;
        if !jobs.is_empty() {
            crate::print(format_table(&jobs).as_bytes()).context("printing active jobs failed")?;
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
                crate::job::drain_status(&crate::iam::HOST.settings),
                Some(crate::job::DrainCheck::Active)
            )
        {
            say(
                "the controller is not draining: new jobs may start while waiting; set \
                 `draining = true` first",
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
            crate::print(format_table(current).as_bytes())
                .context("printing active jobs failed")?;
            say(format_args!(
                "waiting for {} to finish (Ctrl-C detaches without stopping them)",
                counted(current.len(), "active job")
            ));
        }
        Some(prev) if prev != current => {
            let prev_map: BTreeMap<&str, &str> = prev
                .iter()
                .map(|job| (job.id.as_str(), job.state.as_str()))
                .collect();
            let curr_map: BTreeMap<&str, &str> = current
                .iter()
                .map(|job| (job.id.as_str(), job.state.as_str()))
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
                        job.id, job.member, job.state, job.release
                    )),
                    Some(&old) if old != job.state => {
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
    let runtime_jobs = PathBuf::from(format!("/run/user/{}/pumpkin", passwd.uid));
    let runtime_ids = crate::job::ids(&runtime_jobs)?;
    let mut states = systemd_job_states(passwd)?;
    for id in runtime_ids {
        states.entry(id).or_insert_with(|| "runtime".to_owned());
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

fn systemd_job_states(passwd: &UserPasswd) -> Result<BTreeMap<String, String>, String> {
    let runtime_dir = format!("/run/user/{}", passwd.uid);
    let socket = Path::new(&runtime_dir).join("systemd/private");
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
    cmd.uid(passwd.uid)
        .gid(passwd.gid)
        .env("XDG_RUNTIME_DIR", &runtime_dir);
    let listed = run(cmd).map_err(|failure| failure.to_string())?;
    let stdout = stdx::process::printed(listed)?;
    Ok(parse_units(&stdout))
}

fn parse_units(stdout: &str) -> BTreeMap<String, String> {
    let mut states = BTreeMap::new();
    for line in stdout.lines() {
        let mut fields = line.split_whitespace();
        let (Some(unit), Some(_load), Some(active)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if let Some(id) = unit
            .strip_prefix(UNIT_PREFIX)
            .map(|rest| rest.strip_suffix(".service").unwrap_or(rest))
            .filter(|id| !id.is_empty())
        {
            states.insert(id.to_owned(), active.to_owned());
        }
    }
    states
}

fn read_field(path: &Path) -> String {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.lines().next().map(|line| line.trim().to_owned()))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "-".to_owned())
}

fn format_table(jobs: &[ActiveJob]) -> String {
    let id_w = jobs.iter().map(|j| j.id.len()).max().unwrap_or(0);
    let member_w = jobs.iter().map(|j| j.member.len()).max().unwrap_or(0);
    let state_w = jobs.iter().map(|j| j.state.len()).max().unwrap_or(0);
    let release_w = jobs.iter().map(|j| j.release.len()).max().unwrap_or(0);
    let mut out = String::new();
    for job in jobs {
        let _ = writeln!(
            out,
            "{:<id_w$}  {:<member_w$}  {:<state_w$}  {:<release_w$}  {}",
            job.id, job.member, job.state, job.release, job.envelope
        );
    }
    out
}
