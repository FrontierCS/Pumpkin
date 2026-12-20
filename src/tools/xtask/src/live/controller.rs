//! Runs `cargo xtask live controller` against a local Compose deployment built from the checkout.

use std::fmt::Write as _;
use std::fs::Permissions;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, thread};

use stdx::Deadline;
use stdx::process::{self, Bound, Echo, Environment, Failure, Run, Stream};

use super::{
    PUMPKIN_TIMEOUT, checked, controlled, copy_tree, followed, head_commit, holding, kill_job,
    probed, task_repository,
};
use crate::repo::STEP_TIMEOUT;
use crate::{BUILD_TIMEOUT, Result, ran, root, step, target_dir};

/// Names the project after the checkout directory so cleanup can target that checkout's resources.
// As Compose names a project after its directory, kept to the characters a project's name takes:
// https://github.com/compose-spec/compose-go/blob/a6c896cdf0d93008cf78ba1a61b9d72bf3a6e236/cli/options.go#L533-L539
// https://github.com/compose-spec/compose-go/blob/a6c896cdf0d93008cf78ba1a61b9d72bf3a6e236/loader/loader.go#L699-L704
fn project() -> String {
    let dir = root().file_name().unwrap_or_default().to_string_lossy();
    let kept = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let name: String = dir.to_ascii_lowercase().chars().filter(kept).collect();
    format!("pumpkin-live-{name}")
}

const SERVICE: &str = "controller";

const NAME: &str = "lab";

const FIRST: &str = "first";

const OTHER: &str = "other";

const LISTED_EVERY: Duration = Duration::from_secs(5);

/// Allows one minute for the members timer, five seconds of timer accuracy and one poll interval.
const LISTED_BY: Duration = Duration::from_secs(60 + 5 + LISTED_EVERY.as_secs());

const BOOT_TIMEOUT: Duration = Duration::from_mins(1);

const BOOT_POLL: Duration = Duration::from_secs(1);

/// Checks placement, smoke and member isolation on a fresh controller, or manual reaping with
/// `lost`. Cleans up the Compose project before starting and after either check.
pub(crate) fn controller(lost: bool) -> Result<()> {
    let again = if lost {
        "cargo xtask live controller --lost"
    } else {
        "cargo xtask live controller"
    };
    let commit = head_commit()?;
    let repo = task_repository("live/controller/repo")?;
    let scratch = target_dir()?.join("live/controller/scratch");
    if scratch.exists() {
        fs::remove_dir_all(&scratch)
            .map_err(|error| format!("removing {} failed: {error}", scratch.display()))?;
    }
    let deploy = scratch.join("deploy");
    for dir in ["containerd", "controller"] {
        copy_tree(&root().join("deploy").join(dir), &deploy.join(dir))?;
    }
    let compose = Compose {
        project: project(),
        dir: deploy.join("containerd"),
        port: free_port()?,
    };
    compose.down()?;
    eprintln!("xtask: making a controller on containerd with Pumpkin at {commit}");
    let ran = made(&compose, &scratch).and_then(|()| {
        let client = Client::join(&compose, &repo, &scratch, FIRST, &[])?;
        if lost {
            return reaped_after_restart(&compose, &client);
        }
        never_fits(&compose, &client)?;
        smoke(&compose, &client)?;
        let other = Client::join(&compose, &repo, &scratch, OTHER, &[&client])?;
        apart(&compose, &client, &other)?;
        unlisted(&compose, &client, &other)
    });
    let removed = compose.down();
    match (ran, removed) {
        (Ok(()), removed) => removed,
        (Err(error), Ok(())) => Err(format!("{error}: fix it, and run `{again}` again").into()),
        (Err(error), Err(left)) => Err(format!(
            "{error}: fix it, and run `{again}` again; removing the controller failed too: {left}"
        )
        .into()),
    }
}

struct Compose {
    project: String,
    dir: PathBuf,
    port: u16,
}

impl Compose {
    fn command(&self, args: &[&str]) -> Command {
        let mut nerdctl = process::command("nerdctl", Environment::Inherited);
        nerdctl
            .args(["compose", "--project-name", &self.project])
            .args(args)
            .current_dir(&self.dir)
            .env("PUMPKIN_PORT", format!("127.0.0.1:{}", self.port));
        nerdctl
    }

    fn run(&self, args: &[&str], bound: Duration) -> Result<String> {
        let how = Run::new(Bound::Within(bound), Echo::Line).stderr(Stream::Inherited);
        let how = how.named("nerdctl compose");
        let output = ran(&mut self.command(args), how)?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn exec(&self, args: &[&str]) -> Result<String> {
        self.run(
            &[&["exec", "--no-TTY", SERVICE], args].concat(),
            STEP_TIMEOUT,
        )
    }

    fn down(&self) -> Result<()> {
        let args = ["down", "--volumes", "--remove-orphans"];
        self.run(&args, STEP_TIMEOUT)?;
        // Remove the image separately because it was built outside Compose.
        let image = format!("{}-{SERVICE}", self.project);
        let mut listed = process::command("nerdctl", Environment::Inherited);
        listed.args(["image", "ls", "--quiet", &image]);
        let how = || Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent);
        if ran(&mut listed, how())?.stdout.is_empty() {
            return Ok(());
        }
        let mut removed = process::command("nerdctl", Environment::Inherited);
        removed.args(["image", "rm", &image]);
        ran(&mut removed, how()).map(drop)
    }

    fn booted(&self) -> Result<()> {
        let by = Deadline::after(BOOT_TIMEOUT);
        let state = loop {
            let how = Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent);
            let mut running = self.command(&["exec", "--no-TTY", SERVICE]);
            running.args(["systemctl", "is-system-running", "--wait"]);
            let state = process::run(&mut running, how);
            let shown = match &state {
                Ok(output) | Err(Failure::Exited { output, .. }) => {
                    String::from_utf8_lossy(&output.stdout).trim().to_owned()
                }
                Err(_) => String::new(),
            };
            // `systemctl` prints no state until the systemd bus is available.
            if !shown.is_empty() || by.remaining().is_none() {
                break state;
            }
            thread::sleep(BOOT_POLL);
        };
        match state {
            Ok(_) => Ok(()),
            Err(Failure::Exited { .. }) => {
                let failed = self.exec(&["systemctl", "--failed", "--no-legend"])?;
                let install = self.exec(&["journalctl", "--unit=pumpkin-install", "--no-pager"])?;
                Err(format!(
                    "the controller started with units that failed:\n{failed}\nthe install \
                     said:\n{install}"
                )
                .into())
            }
            Err(failure) => Err(failure.to_string().into()),
        }
    }
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

fn made(compose: &Compose, scratch: &Path) -> Result<()> {
    let conf = compose.dir.join("conf");
    fs::create_dir_all(&conf)?;
    fs::copy(
        compose.dir.join("settings.toml"),
        conf.join("settings.toml"),
    )?;
    fs::write(conf.join("members"), "")?;
    // Jobs read the configuration as `pumpkin`, even under a restrictive test umask.
    for file in ["settings.toml", "members"] {
        fs::set_permissions(conf.join(file), Permissions::from_mode(0o644))?;
    }
    let install = scratch.join("install");
    crate::build(Some(install.clone()), install::TARGET_TRIPLE)?;
    let controller = compose.dir.with_file_name("controller");
    let mut build = process::command("nerdctl", Environment::Inherited);
    build
        .args(["build", "--tag"])
        .arg(format!("{}-{SERVICE}", compose.project))
        .arg("--build-context")
        .arg(format!("pumpkin={}", install.display()))
        .arg("--build-context")
        .arg(format!("controller={}", controller.display()))
        .arg(&compose.dir);
    ran(&mut build, step(BUILD_TIMEOUT).named("nerdctl build"))?;
    compose.run(&["up", "--detach", "--no-build"], STEP_TIMEOUT)?;
    compose.booted()
}

struct Client {
    member: &'static str,
    home: PathBuf,
    repo: PathBuf,
}

struct Said {
    passed: bool,
    said: String,
}

impl Client {
    /// Verifies that a new client's key is refused before listing it and accepted after.
    fn join(
        compose: &Compose,
        repo: &Path,
        scratch: &Path,
        member: &'static str,
        listed: &[&Self],
    ) -> Result<Self> {
        let home = scratch.join(member);
        let config = home.join(".config/pumpkin");
        fs::create_dir_all(&config)?;
        let text = format!(
            "[controllers.{NAME}.ssh]\naddress = \"127.0.0.1:{}\"\n",
            compose.port
        );
        fs::write(config.join("pumpkin.toml"), text)?;
        let client = Self {
            member,
            home,
            repo: repo.to_owned(),
        };
        let Said { passed, said } = client.ls()?;
        if passed || !said.contains("refused this machine's key") {
            return Err(format!(
                "`./pumpkin ls` of member {member}'s client, which no list names, said: {said}: \
                 expected that the controller refused its key"
            )
            .into());
        }
        let mut members = listed.to_vec();
        members.push(&client);
        list(compose, &members)?;
        client.until(true)?;
        println!("xtask: the controller admitted member {member}'s key once listed");
        Ok(client)
    }

    fn until(&self, admitted: bool) -> Result<String> {
        let by = Deadline::after(LISTED_BY);
        loop {
            // Poll once more even if the deadline has passed.
            let late = by.remaining().is_none();
            let Said { passed, said } = self.ls()?;
            let refused = !passed && said.contains("refused this machine's key");
            if (admitted && passed) || (!admitted && refused) {
                return Ok(said);
            }
            if late {
                let expected = if admitted {
                    "admits it once it is listed"
                } else {
                    "refuses it once the list no longer names it"
                };
                return Err(format!(
                    "{} s after the members' list changed, `./pumpkin ls` of member {}'s client \
                     said: {said}: expected that the controller {expected} by then, as its \
                     members' timer copies the list each minute",
                    LISTED_BY.as_secs(),
                    self.member
                )
                .into());
            }
            thread::sleep(LISTED_EVERY);
        }
    }

    fn key(&self) -> Result<String> {
        let key = fs::read_to_string(self.home.join(".config/pumpkin/ssh/key.pub"))?;
        Ok(key.trim_end().to_owned())
    }

    fn pumpkin(&self, args: &[&str]) -> Command {
        let mut command = controlled(&self.repo, NAME, args);
        command.env("HOME", &self.home);
        command
    }

    fn said(&self, args: &[&str]) -> Result<Said> {
        let how = Run::new(Bound::Within(PUMPKIN_TIMEOUT), Echo::Silent).named("./pumpkin");
        let output = match process::run(&mut self.pumpkin(args), how) {
            Ok(output) | Err(Failure::Exited { output, .. }) => output,
            Err(failure) => return Err(failure.to_string().into()),
        };
        Ok(Said {
            passed: output.status.success(),
            said: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }

    fn ls(&self) -> Result<Said> {
        self.said(&["ls"])
    }
}

fn list(compose: &Compose, clients: &[&Client]) -> Result<()> {
    let mut lines = String::new();
    for client in clients {
        writeln!(lines, "{} {}", client.member, client.key()?)?;
    }
    let members = compose.dir.join("conf/members");
    fs::write(&members, lines)?;
    fs::set_permissions(members, Permissions::from_mode(0o644))?;
    Ok(())
}

fn apart(compose: &Compose, client: &Client, other: &Client) -> Result<()> {
    let pumpkin = |args: &[&str]| client.pumpkin(args);
    let id = holding(&pumpkin)?;
    let Said { passed, said } = other.said(&["cancel", &id])?;
    let refusal = format!("run {id} on controller `{NAME}` is {}'s", client.member);
    let mut failed = Vec::new();
    if passed || !said.contains(&refusal) {
        failed.push(format!(
            "`./pumpkin cancel {id}` of member {}, whose run it isn't, said: {said}: expected \
             `{refusal}`",
            other.member
        ));
    }
    if left(compose, &id)?.is_empty() {
        failed.push(format!(
            "run {id} has no container after another member's `cancel`: expected it to run on"
        ));
    }
    let Said { said: listed, .. } = client.ls()?;
    let cancelled = client.said(&["cancel", &id])?;
    if !cancelled.passed {
        failed.push(format!(
            "`./pumpkin cancel {id}` of its own member said: {}: expected it to stop the run",
            cancelled.said
        ));
    }
    let left = left(compose, &id)?;
    if !left.is_empty() {
        failed.push(format!(
            "left of run {id} after its member's `cancel`: containers {}",
            left.join(", ")
        ));
    }
    if failed.is_empty() {
        println!(
            "xtask: member {} couldn't cancel member {}'s run {id}, which its own member could",
            other.member, client.member
        );
        return Ok(());
    }
    Err(format!("{}; its member's `ls` said: {listed}", failed.join("; ")).into())
}

fn unlisted(compose: &Compose, client: &Client, other: &Client) -> Result<()> {
    list(compose, &[other])?;
    client.until(false)?;
    println!(
        "xtask: the controller refused member {}'s key once the list no longer named it",
        client.member
    );
    Ok(())
}

fn smoke(compose: &Compose, client: &Client) -> Result<()> {
    let run = client.pumpkin(&["run", "--wait", "smoke/task.star"]);
    let (id, status) = followed(run)?;
    let mut failed = Vec::new();
    if !status.success() {
        failed.push(format!(
            "`./pumpkin run` of run {id} ended with {status}, as it said above"
        ));
    }
    let record = client.repo.join(".pumpkin/runs").join(NAME).join(&id);
    failed.extend(checked(&record, probed));
    let left = left(compose, &id)?;
    if !left.is_empty() {
        failed.push(format!("left of the run: containers {}", left.join(", ")));
    }
    println!("xtask: run {id}, its record {}", record.display());
    if failed.is_empty() {
        println!(
            "xtask: every probe passed, every sandbox is deleted, and nothing of the run is left"
        );
        return Ok(());
    }
    Err(failed.join("; ").into())
}

/// Allows time for source upload, job startup and containerd placement before expecting a refusal.
const REFUSED_BY: Duration = Duration::from_secs(30);

fn never_fits(compose: &Compose, client: &Client) -> Result<()> {
    let online = compose.exec(&["getconf", "_NPROCESSORS_ONLN"])?;
    let cpus: u64 = (online.trim().parse())
        .map_err(|error| format!("`getconf _NPROCESSORS_ONLN` printed `{online}`: {error}"))?;
    let hello = fs::read_to_string(client.repo.join("hello/task.star"))?;
    let needs = r#""needs": {"cpu_millis": 500,"#;
    let needing = |count: usize, cpus: u64| {
        hello.replacen(
            needs,
            &format!(r#""needs": {{"cpu_millis": {},"#, cpus * 1000),
            count,
        )
    };
    let probes = [
        (
            "wide",
            needing(1, cpus + 1),
            "lower the role's `cpu_millis`",
        ),
        ("pair", needing(2, cpus / 2 + 1), "need more whole cores"),
    ];
    let images = || compose.exec(&["ctr", "--namespace", "pumpkin", "images", "ls", "--quiet"]);
    let before = images()?;
    let mut failed = Vec::new();
    for (name, task, refusal) in probes {
        let entry = format!("hello/{name}.star");
        fs::write(client.repo.join(&entry), task)?;
        let asked = Instant::now();
        let Said { passed, said } = client.said(&["run", "--wait", &entry])?;
        let took = asked.elapsed();
        let named = format!("controller `{NAME}`");
        // Refusals should omit the controller's private job paths.
        let internal = said.contains("/home/pumpkin/");
        if passed
            || !said.contains(refusal)
            || !said.contains(&named)
            || internal
            || took > REFUSED_BY
        {
            failed.push(format!(
                "`./pumpkin run --wait {entry}` took {} s and said: {said}: expected a refusal \
                 within {} s that names {named}, says `{refusal}` and no path of the \
                 controller's",
                took.as_secs(),
                REFUSED_BY.as_secs()
            ));
        } else {
            let line = said
                .lines()
                .find(|line| line.contains(refusal))
                .unwrap_or_default();
            println!(
                "xtask: the controller refused {entry}, which never fits it, in {} ms: {line}",
                took.as_millis()
            );
        }
    }
    let after = images()?;
    if after != before {
        failed.push(format!(
            "the controller's engine held images {} before the runs that never fit, and {} \
             after: expected that they built nothing",
            before.split_whitespace().collect::<Vec<_>>().join(", "),
            after.split_whitespace().collect::<Vec<_>>().join(", ")
        ));
    }
    if failed.is_empty() {
        return Ok(());
    }
    Err(failed.join("; ").into())
}

fn reaped_after_restart(compose: &Compose, client: &Client) -> Result<()> {
    // Exercise an in-place upgrade before replacing the controller's container.
    let old = "/etc/systemd/system/pumpkin-boot.service";
    let link = "/etc/systemd/system/multi-user.target.wants/pumpkin-boot.service";
    compose.exec(&["test", "!", "-e", old])?;
    compose.exec(&["cp", "/etc/systemd/system/pumpkin-members.service", old])?;
    compose.exec(&["ln", "--symbolic", old, link])?;
    compose.exec(&["systemctl", "restart", "pumpkin-install.service"])?;
    compose.exec(&["test", "!", "-L", link])?;
    compose.exec(&["test", "!", "-e", old])?;

    let pumpkin = |args: &[&str]| client.pumpkin(args);
    let id = holding(&pumpkin)?;
    let alias = format!("[127.0.0.1]:{}", compose.port);
    kill_job(&client.home, "127.0.0.1", Some(compose.port), &alias, &id)?;
    let mut before = left(compose, &id)?;
    if before.is_empty() {
        return Err(format!("expected lost run {id} to leave containers").into());
    }
    println!("xtask: run {id} is lost: its job was killed; making the controller's container anew");
    let again = ["up", "--detach", "--no-build", "--force-recreate"];
    compose.run(&again, STEP_TIMEOUT)?;
    compose.booted()?;
    let record = format!("/home/pumpkin/.pumpkin/runs/{id}");
    compose.exec(&["test", "-f", &format!("{record}/record.json")])?;
    compose.exec(&["test", "!", "-e", &format!("{record}/outcome.json")])?;
    let mut after = left(compose, &id)?;
    before.sort();
    after.sort();
    if before != after {
        return Err(format!("run {id} had {before:?} before restart and {after:?} after").into());
    }
    let how = Run::new(Bound::Within(PUMPKIN_TIMEOUT), Echo::Silent).named("./pumpkin reap");
    let output = process::run(&mut pumpkin(&["reap"]), how).map_err(|error| error.to_string())?;
    if !String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line == id)
    {
        return Err(format!("expected `./pumpkin reap` to report lost run {id}").into());
    }
    let left = left(compose, &id)?;
    let how = Run::new(Bound::Within(PUMPKIN_TIMEOUT), Echo::Silent).named("./pumpkin wait");
    let waited = match process::run(&mut client.pumpkin(&["wait", &id]), how) {
        Ok(output) | Err(Failure::Exited { output, .. }) => output,
        Err(failure) => return Err(failure.to_string().into()),
    };
    let said = String::from_utf8_lossy(&waited.stderr);
    eprint!("{said}");
    let mut failed = Vec::new();
    if !left.is_empty() {
        failed.push(format!(
            "left of run {id} after the reap: containers {}",
            left.join(", ")
        ));
    }
    if waited.status.code() != Some(1)
        || !said.contains(&format!(
            "run {id} failed: its driver ended without an outcome"
        ))
    {
        failed.push(format!(
            "`./pumpkin wait {id}` ended with {}: expected status 1 and a lost driver",
            waited.status
        ));
    }
    if failed.is_empty() {
        println!("xtask: `./pumpkin reap` reaped lost run {id}, and nothing of it is left");
        return Ok(());
    }
    Err(failed.join("; ").into())
}

fn left(compose: &Compose, id: &str) -> Result<Vec<String>> {
    let filter = format!("labels.\"pumpkin.run\"=={id}");
    let listed = compose.exec(&[
        "ctr",
        "--namespace",
        "pumpkin",
        "containers",
        "ls",
        "--quiet",
        &filter,
    ])?;
    Ok(listed.lines().map(str::to_owned).collect())
}
