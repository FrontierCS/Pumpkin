use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use controller_protocol::link::{self, JobStart, Secrets, StartAnswer};
use jobs::JOBS;
use members::Member;
use provider::RunTag;
use retention::KEPT_DAYS;
use schema::ir::Sha256Digest;
use stdx::Context as _;
use stdx::process::{Bound, Echo, Environment, Failure, Run};

use super::{DrainStatus, Envelopes, OWN, SENT_CONFIG, TREES, credentials_file};

mod preflight;

use preflight::STARTED;

const START_TIMEOUT: Duration = Duration::from_mins(10);

pub fn start(
    home: &Path,
    start: JobStart,
    secrets: &Secrets<'_>,
    member: &Member,
) -> Result<StartAnswer, String> {
    let id = RunTag::try_from(start.id.clone())?;
    let name = super::unit_name(&id);
    let id = id.as_str();
    let dir = home.join(JOBS).join(id);
    let keys_match = start.key_bytes.len() == start.sent.upstreams.key_files().len();
    if preflight::check(&dir, &start.project, keys_match)? == preflight::Decision::AlreadyStarted {
        return Ok(StartAnswer::AlreadyStarted);
    }
    let envelopes = match super::drain_status(&aws_host::JOB.settings) {
        None => None,
        Some(DrainStatus {
            drain: Ok(None),
            envelopes,
            ..
        }) => Some(envelopes),
        Some(DrainStatus {
            drain: Ok(Some(drain)),
            named,
            ..
        }) => return Err(super::drained(&named, &drain)),
        Some(DrainStatus {
            drain: Err(refused),
            ..
        }) => return Err(refused),
    };
    let jobs = jobs::tmpfs()?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&jobs)
        .context(jobs.display())?;
    let _locked = super::lock_jobs(&jobs)?;
    if dir.try_exists().context(dir.display())? {
        if preflight::already_started(&dir) {
            return Ok(StartAnswer::AlreadyStarted);
        }
        return Ok(unconfirmed(
            &name,
            &jobs.join(id),
            "a previous start reserved this job id",
        ));
    }
    super::store::required(&home.join(super::STORE), &start.tree)?;
    let pumpkin = installed(home, &start.install)?;
    let job = new_job(&home.join(JOBS), id, member, envelopes)?;
    let sent = new_job_dir(&jobs, id, 0o700)?;
    let tree = new_job_dir(&home.join(TREES).join(&start.project), id, 0o755)?;
    let workspace = home.join(workspace::DIR);
    symlink(&workspace, tree.path().join(workspace::DIR)).context(tree.path().display())?;
    write_sent(&start, sent.path(), secrets)?;
    let mut answer = launch(&pumpkin, &name, start, tree.path(), sent.path(), job.path())?;
    let job = job.keep();
    drop((sent.keep(), tree.keep()));
    if let StartAnswer::Started { unrecorded } = &mut answer {
        let receipt = job.join(STARTED);
        if let Err(error) = File::create(&receipt) {
            let message = format!(
                "{name} started but writing {} failed: {error}",
                receipt.display()
            );
            *unrecorded = Some(message);
        }
    }
    Ok(answer)
}

fn new_job(
    jobs: &Path,
    id: &str,
    member: &Member,
    envelopes: Option<Envelopes>,
) -> Result<Made, String> {
    fs::create_dir_all(jobs).context(jobs.display())?;
    let staged = tempfile::Builder::new()
        .prefix(".")
        .permissions(fs::Permissions::from_mode(0o755))
        .tempdir_in(jobs)
        .context(jobs.display())?;
    jobs::write_member(staged.path(), member)?;
    super::release::write(staged.path(), envelopes)?;
    let dir = jobs.join(id);
    fs::rename(staged.path(), &dir).context(dir.display())?;
    drop(staged.keep());
    Ok(Made {
        path: dir,
        kept: false,
    })
}

struct Made {
    path: PathBuf,
    kept: bool,
}

impl Made {
    fn path(&self) -> &Path {
        &self.path
    }

    fn keep(mut self) -> PathBuf {
        self.kept = true;
        self.path.clone()
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn new_job_dir(parent: &Path, id: &str, mode: u32) -> Result<tempfile::TempDir, String> {
    fs::create_dir_all(parent).context(parent.display())?;
    tempfile::Builder::new()
        .prefix(id)
        .rand_bytes(0)
        .permissions(fs::Permissions::from_mode(mode))
        .tempdir_in(parent)
        .context(parent.join(id).display())
}

const SYSTEMD: Environment = Environment::Only(&[
    "HOME",
    "PATH",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
]);

fn launch(
    pumpkin: &Path,
    name: &str,
    start: JobStart,
    tree: &Path,
    sent: &Path,
    job: &Path,
) -> Result<StartAnswer, String> {
    let mut unit = stdx::process::command("systemd-run", SYSTEMD);
    unit.args(["--user", "--quiet", "--expand-environment=no"])
        .arg(format!("--unit={name}"))
        .arg(format!("--working-directory={}", tree.display()))
        .arg("--property=ExitType=cgroup")
        .arg(format!(
            "--property=ExecStopPost=/usr/bin/rm --recursive --force {}",
            sent.display()
        ))
        .arg(format!(
            "--property=StandardOutput=append:{}/out",
            job.display()
        ))
        .arg(format!(
            "--property=StandardError=append:{}/log",
            job.display()
        ))
        .arg("--")
        .arg(pumpkin)
        .args([
            "controller",
            "job",
            &start.id,
            "--tree",
            start.tree.hex(),
            "--",
            "run",
        ])
        .args(start.words);
    let how = Run::new(Bound::Within(START_TIMEOUT), Echo::Silent);
    let (problem, exited) = match &stdx::process::run(&mut unit, how) {
        Ok(_) => return Ok(StartAnswer::Started { unrecorded: None }),
        Err(failure @ (Failure::Unstarted { .. } | Failure::Unended { started: false, .. })) => {
            return Err(failure.to_string());
        }
        Err(failure @ Failure::Exited { output, .. }) => {
            (failure.unadvised(), output.status.code().is_some())
        }
        Err(failure @ (Failure::Unwatched { .. } | Failure::Unended { started: true, .. })) => {
            (failure.unadvised(), false)
        }
    };
    after_launch(name, sent, job, &problem, exited)
}

fn after_launch(
    name: &str,
    sent: &Path,
    job: &Path,
    problem: &str,
    exited: bool,
) -> Result<StartAnswer, String> {
    if job.join(OWN).is_symlink() {
        return Ok(StartAnswer::Started { unrecorded: None });
    }
    let absent = exited && {
        let mut show = stdx::process::command("systemctl", SYSTEMD);
        show.args(["--user", "show", "--property=LoadState", "--value", name]);
        let how = Run::new(Bound::Within(Duration::from_secs(10)), Echo::Silent);
        let state = stdx::process::run(&mut show, how);
        state.is_ok_and(|state| state.stdout == b"not-found\n")
    };
    match sent.try_exists() {
        Ok(false) => Ok(StartAnswer::Started { unrecorded: None }),
        Ok(true) if absent => Err(format!(
            "{problem}: fix what `systemd-run` reports and run the command again"
        )),
        _ => Ok(unconfirmed(name, sent, problem)),
    }
}

fn unconfirmed(name: &str, sent: &Path, problem: &str) -> StartAnswer {
    StartAnswer::Unconfirmed {
        message: format!(
            "{problem}; the start of {name} is unconfirmed: check `systemctl --user status {name}` and `journalctl --user -u {name}` on the controller; if it never ran, remove {} there and run the task again",
            sent.display()
        ),
    }
}

fn write_sent(start: &JobStart, sent: &Path, secrets: &Secrets<'_>) -> Result<(), String> {
    let config = toml::to_string(&start.sent)
        .map_err(|error| format!("writing the job's configuration: {error}"))?;
    let write = |name: &str, bytes: &[u8]| {
        let path = sent.join(name);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut file| file.write_all(bytes))
            .context(path.display())
    };
    let args =
        serde_json::to_vec(&start.operator_args).context("encoding the operator's arguments")?;
    write(super::OPERATOR_ARGS, &args)?;
    write(SENT_CONFIG, config.as_bytes())?;
    let Secrets { keys, credentials } = secrets;
    for (name, key) in start.sent.upstreams.key_files().zip(keys) {
        write(&name, key)?;
    }
    for (kind, credential) in credentials {
        write(&credentials_file(*kind), credential)?;
    }
    Ok(())
}

fn installed(home: &Path, install: &Sha256Digest) -> Result<PathBuf, String> {
    let root = home.join(link::install(install));
    let pumpkin = root.join("bin").join(install::File::Pumpkin.name());
    if !pumpkin.try_exists().context(pumpkin.display())? {
        return Err(format!(
            "{} is missing, as a prune removes an install that none used for {KEPT_DAYS} days: \
             run the command again to install it there",
            pumpkin.display()
        ));
    }
    let marked = File::open(&root).and_then(|root| root.set_modified(SystemTime::now()));
    marked.context(root.display())?;
    Ok(pumpkin)
}
