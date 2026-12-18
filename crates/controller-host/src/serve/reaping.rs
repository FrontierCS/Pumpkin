//! Stops jobs by their systemd unit and reaps runs of this build using the client's credentials,
//! streaming what each reap did as it ends.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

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

/// Answers `request`, as [`cancelled`] does, or refuses it.
pub(super) fn cancel(
    output: &mut impl Write,
    home: &Path,
    request: CancelRequest,
    body: &[u8],
    member: &Member,
) -> io::Result<()> {
    let answer = cancelled(output, home, request, body, member);
    cancel::write(output, answer)
}

/// Stops job `request.id`, refusing, with nothing done, one of another member's than `member`
/// unless `request.any_member`.
fn cancelled(
    output: &mut impl Write,
    home: &Path,
    request: CancelRequest,
    body: &[u8],
    member: &Member,
) -> Result<CancelAnswer, String> {
    let tag = RunTag::try_from(request.id)?;
    let id = tag.as_str();
    let jobs = jobs::tmpfs()?;
    // A listing can see the durable job directory while Start is still submitting its unit.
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
        // A job whose member can't be read may be another's, so it is refused as theirs is.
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
        // The driver can publish its record between the first check and the stop.
        if !super::exists(&record)? {
            return Ok(CancelAnswer::Unstarted);
        }
    }
    match runtime::writer(&record) {
        Ok(Writer::This) => {}
        writer => {
            // The unit can be stopped even when its record's writer cannot be read.
            stop(&tag, &held)?;
            let writer = match writer {
                Ok(Writer::Other(build)) => Some(build),
                _ => None,
            };
            return Ok(CancelAnswer::Stopped { writer });
        }
    }
    let modal = modal(request.modal_bytes.map(|_| body))?;
    let runs = Workspace::find()?.runs_utf8()?;
    let record = Record::find(Path::new(&runs), id)?;
    if reap::signalled(&record)? {
        cancel::stopping(output).context("writing that the run stops failed")?;
    }
    let scope = Scope::Controller(modal.as_ref().map(NamedTempFile::path));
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
    // ExecStopPost removes the keys, but it may not have run whole: systemd's stop timeout kills
    // it.
    match fs::remove_dir_all(held) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed.context(held.display()),
    }
}

/// A Modal configuration kept in tmpfs for the duration of this request.
fn modal(body: Option<&[u8]>) -> Result<Option<NamedTempFile>, String> {
    let Some(body) = body else { return Ok(None) };
    let runtime = jobs::runtime_dir()?;
    let mut file = tempfile::Builder::new()
        .prefix("pumpkin-modal.")
        .tempfile_in(&runtime)
        .context(runtime.display())?;
    file.write_all(body).context(file.path().display())?;
    Ok(Some(file))
}

/// Reaps the ended or lost runs below `home` that this build wrote, with the Modal configuration
/// in `body` if `request` has one, and streams what came of each run, or refuses.
pub(super) fn reap(
    output: &mut impl Write,
    home: &Path,
    request: ReapRequest,
    body: &[u8],
) -> io::Result<()> {
    let swept = modal(request.modal_bytes.map(|_| body)).and_then(|modal| {
        let scope = Scope::Controller(modal.as_ref().map(NamedTempFile::path));
        let runs = workspace::runs_below(home);
        scope.sweep(&runs, |reaping| {
            ReapRequest::write_run(output, &reaping).context("writing a run's reap failed")
        })
    });
    match swept {
        Ok(()) => frame::write(output, &ReapHead::Reaped, &[]),
        Err(message) => refuse(output, message),
    }
}
