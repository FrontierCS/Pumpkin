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
use provider::RunTag;
use reap::Scope;
use runtime::{Record, Writer};
use schema::frame;
use stdx::Context as _;
use stdx::process::{Bound, Echo, Environment, Run};
use tempfile::NamedTempFile;
use voice::next;
use workspace::Workspace;

use crate::job;

pub(super) fn cancel(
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
    let tag = RunTag::try_from(request.id.clone())?;
    let id = tag.as_str();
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
        let any = next::again("cancel", &["--any-member".to_owned()], &[id.to_owned()]);
        match jobs::member(&dir) {
            Ok(owner) if owner == *member => {}
            Ok(owner) => return Err(format!("run {id} is {owner}'s: to stop it: {any}")),
            Err(error) => {
                return Err(format!(
                    "run {id} names a member that can't be read: {error}: to stop it: {any}"
                ));
            }
        }
    }
    let held = jobs.join(id);
    let record = workspace::runs_below(home).join(id);
    if !super::exists(&record)? {
        stop(&tag, &held)?;
        if !super::exists(&record)? {
            return Ok(CancelAnswer::Unstarted);
        }
    }
    match runtime::writer(&record) {
        Ok(Writer::This) => {}
        writer => {
            stop(&tag, &held)?;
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
    let mut ctl = stdx::process::command(
        "systemctl",
        Environment::Only(&[
            "HOME",
            "PATH",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
        ]),
    );
    ctl.arg("--user").arg("stop").arg(&unit);
    let how = Run::new(Bound::Within(Duration::from_mins(10)), Echo::Silent);
    if let Err(failure) = stdx::process::run(&mut ctl, how) {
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

pub(super) fn reap(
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
