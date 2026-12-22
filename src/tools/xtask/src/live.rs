mod controller;

use std::convert::Infallible;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

use stdx::process::{self, Bound, Echo, Environment, Failure, Run, Stream};

pub use self::controller::controller;
use crate::repo::{Repo, STEP_TIMEOUT};
use crate::{BUILD_TIMEOUT, Result, embedded, root, step, subcommand, target_dir, tools, wait};

const PUMPKIN_TIMEOUT: Duration = Duration::from_hours(1);

const CHECKS_PER_SANDBOX: usize = 6;

pub fn containerd() -> Result<()> {
    let mut test = containerd_tests()?;
    test.env_remove("UPDATE_EXPECT");
    let how = step(BUILD_TIMEOUT).named("cargo nextest run");
    match process::run(&mut test, how) {
        Ok(_) => Ok(()),
        Err(failure @ Failure::Exited { .. }) => {
            Err(format!("{failure}, and run `cargo xtask live containerd` again").into())
        }
        Err(failure) => Err(failure.to_string().into()),
    }
}

fn containerd_tests() -> Result<Command> {
    embedded::build(embedded::Profile::Release)?;
    let test = [
        "nextest",
        "run",
        "--workspace",
        "--locked",
        "--profile",
        "live",
        "--run-ignored",
        "only",
    ];
    subcommand(tools::NEXTEST, &test)
}

fn holding(pumpkin: &dyn Fn(&[&str]) -> Command) -> Result<String> {
    let args = [
        "run",
        "--arg",
        "hold=true",
        "--arg",
        "deadline_seconds=120",
        "smoke/task.star",
    ];
    let how = Run::new(Bound::Within(PUMPKIN_TIMEOUT), Echo::Silent)
        .stderr(Stream::Inherited)
        .named("./pumpkin run");
    let ran = process::run(&mut pumpkin(&args), how).map_err(|failure| failure.to_string())?;
    let id = String::from_utf8_lossy(&ran.stdout).trim().to_owned();
    if id.is_empty() {
        return Err(
            "`./pumpkin run` printed no run id: expected the id of the run it started".into(),
        );
    }
    held(pumpkin(&["wait", &id]), &id, 1)?;
    Ok(id)
}

/// Follows `./pumpkin wait` until `leases` leases of run `id` are ready.
fn held(mut wait: Command, id: &str, leases: usize) -> Result<()> {
    let mut ready = 0;
    let waited = followed(&mut wait, "./pumpkin wait", |line| {
        if wait::lease_ready(line) {
            ready += 1;
        }
        if ready == leases {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    match waited {
        ControlFlow::Break(()) => Ok(()),
        ControlFlow::Continue(ended) => {
            ended?;
            Err(
                format!("run {id} ended before its {leases} leases were ready, as it said above")
                    .into(),
            )
        }
    }
}

/// Runs `pumpkin` as `name`, showing each line of its standard error and giving it to `line`, which
/// may end it. Gives how it exited.
fn followed<B>(
    pumpkin: &mut Command,
    name: &str,
    mut line: impl FnMut(&str) -> ControlFlow<B>,
) -> ControlFlow<B, Result<ExitStatus>> {
    let how = Run::new(Bound::Within(PUMPKIN_TIMEOUT), Echo::Silent)
        .stdout(Stream::Inherited)
        .named(name);
    let ran = process::follow(pumpkin, how, |text| {
        eprintln!("{text}");
        line(text)
    })?;
    ControlFlow::Continue(match ran {
        Ok(Output { status, .. }) => Ok(status),
        Err(Failure::Exited { output, .. }) => Ok(output.status),
        Err(failure) => Err(failure.to_string().into()),
    })
}

fn kill_job(home: &Path, host: &str, port: Option<u16>, alias: &str, id: &str) -> Result<()> {
    let kill = format!("systemctl --user kill --signal=KILL pumpkin-job-{id}");
    let mut ssh = ssh(home, port, alias);
    ssh.arg(format!("pumpkin@{host}")).arg(&kill);
    let how = Run::new(Bound::Within(STEP_TIMEOUT), Echo::Line).named("ssh");
    process::run(&mut ssh, how).map_err(|failure| failure.to_string())?;
    Ok(())
}

fn ssh(home: &Path, port: Option<u16>, alias: &str) -> Command {
    let kept = home.join(".config/pumpkin/ssh");
    let known_hosts = format!("UserKnownHostsFile={}", kept.join("known_hosts").display());
    let mut ssh = process::command("ssh", Environment::Inherited);
    ssh.args(["-F", "/dev/null", "-i"])
        .arg(kept.join("key"))
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            &known_hosts,
            "-o",
            &format!("HostKeyAlias={alias}"),
        ]);
    if let Some(port) = port {
        ssh.args(["-o", &format!("Port={port}")]);
    }
    ssh
}

fn head_commit() -> Result<String> {
    let repo = Repo { root: root() };
    let commit = repo.git(["rev-parse", "HEAD"])?;
    let changed = repo.git(["status", "--porcelain", "--untracked-files=no"])?;
    if !changed.is_empty() {
        return Err(format!(
            "the working tree has changes that `HEAD` doesn't hold, and a live run builds `HEAD`: \
             commit them, or stash them:\n{changed}"
        )
        .into());
    }
    Ok(commit)
}

fn task_project(dir: &str) -> Result<PathBuf> {
    let repo = target_dir()?.join(dir);
    let made =
        |path: &Path, error: std::io::Error| format!("writing {} failed: {error}", path.display());
    fs::create_dir_all(&repo).map_err(|error| made(&repo, error))?;
    let read = |error: std::io::Error| format!("reading {} failed: {error}", repo.display());
    for entry in fs::read_dir(&repo).map_err(read)? {
        let entry = entry.map_err(read)?;
        if entry.file_name() == ".git" || entry.file_name() == ".pumpkin" {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.map_err(|error| format!("removing {} failed: {error}", path.display()))?;
    }
    copy_tree(&root().join("docs/examples"), &repo)?;
    copy_tree(
        &root().join("src/tools/xtask/src/live/smoke"),
        &repo.join("smoke"),
    )?;
    let workspace = repo.join(".pumpkin");
    crate::build(Some(workspace), install::TARGET_TRIPLE)?;
    let entry = repo.join("pumpkin");
    std::os::unix::fs::symlink(".pumpkin/bin/pumpkin", &entry)
        .map_err(|error| made(&entry, error))?;
    Ok(repo)
}

fn pumpkin(repo: &Path) -> Command {
    let mut command = process::command(repo.join("pumpkin"), Environment::Cargo);
    command
        .current_dir(repo)
        .env_remove("PUMPKIN_WORKSPACE")
        .env_remove("PUMPKIN_LAUNCHER");
    command
}

fn controlled(repo: &Path, name: &str, args: &[&str]) -> Command {
    let mut command = pumpkin(repo);
    if let Some((first, rest)) = args.split_first() {
        command.arg(first).args(["--controller", name]).args(rest);
    }
    command
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).map_err(|error| format!("making {} failed: {error}", to.display()))?;
    let entries = fs::read_dir(from)
        .map_err(|error| format!("reading {} failed: {error}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("reading {} failed: {error}", from.display()))?;
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        if entry.path().is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|error| format!("copying {} failed: {error}", from.display()))?;
        }
    }
    Ok(())
}

/// Runs `./pumpkin run` to its end, and gives the ID of the run that it said it sent to a
/// controller, with how it exited.
fn sent(mut run: Command) -> Result<(String, ExitStatus)> {
    let mut id = None;
    let ran = followed(&mut run, "./pumpkin run", |line| {
        if id.is_none()
            && let Some(rest) = line.strip_prefix("pumpkin: run ")
            && let Some((run, _)) = rest.split_once(" goes to controller ")
        {
            id = Some(run.to_owned());
        }
        ControlFlow::<Infallible>::Continue(())
    });
    let ControlFlow::Continue(status) = ran;
    let status = status?;
    match id {
        Some(id) => Ok((id, status)),
        None => Err(format!(
            "`./pumpkin run` ended with {status} before it started a run, as it said above: fix \
             that, and run this again"
        )
        .into()),
    }
}

fn checked(record: &Path, result: impl FnOnce(&[serde_json::Value]) -> Vec<String>) -> Vec<String> {
    let mut failed = Vec::new();
    let outcome = read(&record.join("outcome.json")).unwrap_or_else(|error| {
        failed.push(error);
        serde_json::Value::Null
    });
    if outcome["state"] != "finished" {
        failed.push(format!("the run didn't finish: {}", outcome["state"]));
    }
    let driver = &outcome["driver"];
    println!("driver used: {driver}");
    let id = record.file_name().unwrap_or_default().to_string_lossy();
    let unit = format!("pumpkin-job-{id}.service");
    if driver["job"]["unit"] != unit.as_str() {
        failed.push(format!(
            "what the driver used names no job's unit {unit}: {driver}"
        ));
    }
    match outcome["verdict"]["result"]["values"].as_array() {
        Some(values) => failed.extend(result(values)),
        None => failed.push(format!(
            "the run has no result: its verdict is {}",
            outcome["verdict"]
        )),
    }
    let mut dirs = vec![record.join("agents/agent")];
    for kind in ["jobs", "leases"] {
        if let Ok(entries) = fs::read_dir(record.join(kind)) {
            dirs.extend(entries.flatten().map(|entry| entry.path()));
        }
    }
    for dir in dirs {
        let sandbox = match read(&dir.join("sandbox.json")) {
            Ok(sandbox) => sandbox,
            Err(error) => {
                failed.push(error);
                continue;
            }
        };
        let deleted = sandbox["delete"]["state"].as_str().unwrap_or("not deleted");
        println!(
            "sandbox {} on {}: {deleted}",
            sandbox["id"], sandbox["provider"]
        );
        if deleted != "deleted" {
            failed.push(format!("sandbox {} is {deleted}", sandbox["id"]));
        }
    }
    failed
}

fn probed(values: &[serde_json::Value]) -> Vec<String> {
    let detail = (values.iter())
        .find(|value| value["name"] == "detail")
        .and_then(|detail| detail["value"].as_array())
        .cloned()
        .unwrap_or_default();
    let mut failed = Vec::new();
    let sandboxes = 3;
    for line in &detail {
        let line = line.as_str().unwrap_or_default();
        println!("probe: {line}");
        if !line.contains(": ok (") {
            failed.push(format!("a probe failed: {line}"));
        }
    }
    if detail.len() != sandboxes * CHECKS_PER_SANDBOX {
        failed.push(format!(
            "the final call returned {} probe lines: expected {} for {sandboxes} sandboxes",
            detail.len(),
            sandboxes * CHECKS_PER_SANDBOX
        ));
    }
    failed
}

fn read(path: &Path) -> std::result::Result<serde_json::Value, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("reading {} failed: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("{} isn't JSON: {error}", path.display()))
}
