use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use config::ClientPartKind;
use controller_link::cancel;
use controller_link::stream::refuse;
use controller_protocol::link::{CancelAnswer, CancelRequest, ReapHead, ReapRequest};
use members::Member;
use process::{Bound, Environment, Run};
use provider::RunTag;
use reap::Scope;
use runtime::{Record, Writer};
use schema::frame;
use stdx::Context as _;
use tempfile::NamedTempFile;
use workspace::Workspace;

use crate::job;

pub fn cancel(
    output: &mut impl Write,
    home: &Path,
    request: &CancelRequest,
    body: &[u8],
    member: &Member,
) -> io::Result<()> {
    let answer = cancelled(output, home, request, body, member);
    cancel::write(output, answer)
}

fn cancelled(
    output: &mut impl Write,
    home: &Path,
    request: &CancelRequest,
    body: &[u8],
    member: &Member,
) -> Result<CancelAnswer, String> {
    let id = request.id.as_str();
    let jobs = jobs::tmpfs()?;
    match File::open(&jobs) {
        Ok(jobs) => jobs.lock_shared().context("waiting for the job to start")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context(jobs.display()),
    }
    let dir = home.join(jobs::JOBS).join(id);
    if !super::exists(&dir)? {
        return Err(format!("there is no job {id} here"));
    }
    if !request.any_member {
        let any = "repeat the cancel command with `--any-member`";
        match jobs::member(&dir) {
            Ok(owner) if owner == *member => {}
            Ok(owner) => return Err(format!("run {id} is {owner}'s: {any}")),
            Err(error) => {
                return Err(format!(
                    "run {id} names a member that can't be read: {error}: {any}"
                ));
            }
        }
    }
    let held = jobs.join(id);
    let record = workspace::runs_below(home).join(id);
    if !super::exists(&record)? {
        stop(&request.id, &held)?;
        if !super::exists(&record)? {
            return Ok(CancelAnswer::Unstarted);
        }
    }
    match runtime::writer(&record) {
        Ok(Writer::This) => {}
        writer => {
            stop(&request.id, &held)?;
            if !runtime::left_nothing(&record) {
                let build = match writer {
                    Ok(Writer::Other(build)) => format!("pumpkin {build}"),
                    Ok(Writer::Older | Writer::This) => "an older pumpkin".to_owned(),
                    Err(error) => format!("a pumpkin that can't be told ({error})"),
                };
                let message = format!(
                    "run {id} has ended, and {build} made it: to remove what it may have left, \
                     cancel it with that build"
                );
                return Ok(CancelAnswer::EndedUnreaped { message });
            }
            let writer = match writer {
                Ok(Writer::Other(build)) => Some(build),
                _ => None,
            };
            return Ok(CancelAnswer::Stopped { writer });
        }
    }
    let credentials = in_tmpfs(request.credentials(body)?)?;
    let runs = Workspace::find()?.runs_utf8()?;
    let record = Record::find(Path::new(&runs), id)?;
    if reap::signalled(&record)? {
        cancel::stopping(output).context("writing that the run stops failed")?;
    }
    let scope = Scope::Controller(paths(&credentials));
    Ok(match scope.ended(&record)? {
        Ok(reaped) => CancelAnswer::Ended { reaped },
        Err(message) => CancelAnswer::EndedUnreaped { message },
    })
}

fn stop(id: &RunTag, held: &Path) -> Result<(), String> {
    let unit = job::unit_name(id);
    if !super::exists(held)? {
        return Ok(());
    }
    let mut ctl = process::command(
        "systemctl",
        Environment::Only(&[
            "HOME",
            "PATH",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
        ]),
    );
    ctl.arg("--user").arg("stop").arg(&unit);
    let how = Run::new(Bound::Within(Duration::from_mins(10)));
    if let Err(failure) = process::run(&mut ctl, how) {
        return if super::exists(held)? {
            Err(failure.to_string())
        } else {
            Ok(())
        };
    }
    match fs::remove_dir_all(held) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed.context(held.display()),
    }
}

fn in_tmpfs(
    credentials: BTreeMap<ClientPartKind, &[u8]>,
) -> Result<BTreeMap<ClientPartKind, NamedTempFile>, String> {
    if credentials.is_empty() {
        return Ok(BTreeMap::new());
    }
    let runtime = jobs::runtime_dir()?;
    let mut files = BTreeMap::new();
    for (kind, credential) in credentials {
        let mut file = tempfile::Builder::new()
            .prefix(&format!("pumpkin-{}.", kind.name()))
            .tempfile_in(&runtime)
            .context(runtime.display())?;
        file.write_all(credential).context(file.path().display())?;
        files.insert(kind, file);
    }
    Ok(files)
}

fn paths(files: &BTreeMap<ClientPartKind, NamedTempFile>) -> BTreeMap<ClientPartKind, &Path> {
    (files.iter())
        .map(|(kind, file)| (*kind, file.path()))
        .collect()
}

pub fn reap(
    output: &mut impl Write,
    home: &Path,
    request: &ReapRequest,
    body: &[u8],
) -> io::Result<()> {
    let swept = (request.credentials(body))
        .and_then(in_tmpfs)
        .and_then(|credentials| {
            let scope = Scope::Controller(paths(&credentials));
            let runs = workspace::runs_below(home);
            if !super::exists(&runs)? {
                return Ok(());
            }
            scope.sweep(&runs, |reaping| {
                ReapRequest::write_run(output, &reaping).context("writing a run's reap failed")
            })
        });
    match swept {
        Ok(()) => frame::write(output, &ReapHead::Reaped, &[]),
        Err(message) => refuse(output, message),
    }
}
