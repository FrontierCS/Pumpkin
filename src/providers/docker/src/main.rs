#![expect(
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "a program of its own, which Pumpkin bounds and gives few variables, and which answers \
              on its standard output"
)]

use std::ffi::OsStr;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitCode, Stdio};

use provider_calls::{Call, Checked, Create, Delete, Deleted, Session, VERSION};
use scripts::SANDBOX;
use serde::{Deserialize, Serialize};

mod scripts;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    host: Option<String>,
    #[serde(default)]
    daemon: String,
}

// Older ones let a container on an internal network send data out by DNS:
// https://github.com/moby/moby/security/advisories/GHSA-mq39-4gv4-mvpx
const OLDEST: [u32; 3] = [25, 0, 5];

fn main() -> ExitCode {
    let done = Call::asked(std::env::args_os()).and_then(|call| match call {
        Call::Check(create) => check(&create),
        Call::Create(create) => self::create(&create),
        Call::Session(session) => Err(self::session(&session)),
        Call::Delete(delete) => self::delete(&delete),
    });
    let Err(why) = done else {
        return ExitCode::SUCCESS;
    };
    eprintln!("{why}");
    ExitCode::FAILURE
}

fn check(create: &Create<Settings>) -> Result<(), String> {
    let docker = Docker::reached(&create.settings)?;
    let has = "{{.OSType}}/{{.Architecture}} {{.NCPU}} {{.MemTotal}}";
    let has = docker.run(&["info", "--format", has])?;
    let (platform, has) = has.split_once(' ').unwrap_or_default();
    if platform != "linux/x86_64" {
        return Err(format!(
            "the daemon's machine is `{platform}`, and the sandboxes' images are for `linux/x86_64`: \
             name the daemon of such a machine"
        ));
    }
    let numbers = has.split(' ').filter_map(|number| number.parse().ok());
    let [cpus, memory_bytes] = numbers.collect::<Vec<u64>>()[..] else {
        return Err(format!("`docker info` printed `{has}`"));
    };
    let Create {
        cpu_millis: asked,
        memory_bytes: bytes,
        ..
    } = create;
    if *asked > cpus * 1000 || *bytes > memory_bytes {
        return Err(format!(
            "the daemon's machine has {cpus} CPUs and {memory_bytes} bytes of memory: a sandbox can't \
             have {asked} thousandths of a CPU and {bytes} bytes there"
        ));
    }
    answer(&Checked { version: VERSION })
}

fn create(create: &Create<Settings>) -> Result<(), String> {
    let docker = Docker::reached(&create.settings)?;
    let mut shell = docker.shell(&scripts::create(create));
    let status = shell.stdin(Stdio::null()).status();
    let status = status.map_err(|error| format!("starting a shell failed: {error}"))?;
    if !status.success() {
        return Err("starting the containers failed".to_owned());
    }
    Ok(())
}

fn session(session: &Session<Settings>) -> String {
    let docker = Docker {
        host: session.settings.host.as_deref(),
    };
    let error = docker.shell(&scripts::session(session)).exec();
    format!("starting a shell failed: {error}")
}

fn delete(delete: &Delete<Settings>) -> Result<(), String> {
    let docker = Docker::reached(&delete.settings)?;
    let id = &delete.id;
    let ours = format!("--filter=label={SANDBOX}={id}");
    let format = "--format={{.Names}}\t{{.State}}\t{{.Status}}";
    let listed = docker.run(&["ps", "--all", format, &ours])?;
    let networks = docker.run(&["network", "ls", "--quiet", &ours])?;
    let (mut containers, mut found) = (Vec::new(), Vec::new());
    for line in listed.lines().rev() {
        let [name, state, status] = line.splitn(3, '\t').collect::<Vec<_>>()[..] else {
            return Err(format!("`docker ps` printed `{line}`"));
        };
        let mut there = format!("{} {status}", name.trim_start_matches(&format!("{id}.")));
        let logs = docker.logs(name);
        if state != "running" && !logs.is_empty() {
            there = format!("{there}: {logs}");
        }
        containers.push(name);
        found.push(there);
    }
    if !containers.is_empty() {
        docker.run(&[&["rm", "--force", "--volumes"][..], &containers].concat())?;
    }
    let networks: Vec<&str> = networks.split_whitespace().collect();
    if !networks.is_empty() {
        docker.run(&[&["network", "rm"][..], &networks].concat())?;
        found.push("its network".to_owned());
    }
    let found = (!found.is_empty()).then(|| found.join(", "));
    answer(&Deleted { found })
}

fn answer(answer: &impl Serialize) -> Result<(), String> {
    let answer = serde_json::to_string(answer).map_err(|error| error.to_string())?;
    println!("{answer}");
    Ok(())
}

struct Docker<'a> {
    host: Option<&'a str>,
}

impl<'a> Docker<'a> {
    fn reached(settings: &'a Settings) -> Result<Self, String> {
        let docker = Self {
            host: settings.host.as_deref(),
        };
        let info = docker.run(&["info", "--format", "{{.ID}} {{.ServerVersion}}"])?;
        let (daemon, version) = info.split_once(' ').unwrap_or((&info, ""));
        let numbers = version
            .split(['.', '-'])
            .map_while(|part| part.parse().ok());
        if numbers.collect::<Vec<u32>>() < OLDEST.to_vec() {
            return Err(format!(
                "this Docker daemon is of version `{version}`: update it to {} or later, as older \
                 ones let a container without a way out send data by DNS",
                OLDEST.map(|part| part.to_string()).join(".")
            ));
        }
        if daemon != settings.daemon {
            return Err(format!(
                "this Docker daemon's ID is `{daemon}`, and the settings name `{}`: set `daemon` \
                 to it if the sandboxes are to run there",
                settings.daemon
            ));
        }
        Ok(docker)
    }

    fn shell(&self, script: &str) -> Command {
        let mut shell = Command::new("sh");
        shell.args(["-ec", script]);
        if let Some(host) = self.host {
            shell.env("DOCKER_HOST", host);
        }
        shell
    }

    fn command(&self, args: &[impl AsRef<OsStr>]) -> Command {
        let mut docker = Command::new("docker");
        if let Some(host) = self.host {
            docker.args(["--host", host]);
        }
        docker.args(args);
        docker
    }

    fn run<A: AsRef<OsStr>>(&self, args: &[A]) -> Result<String, String> {
        let mut docker = self.command(args);
        let output = docker
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output();
        let output = output.map_err(|error| format!("starting `docker` failed: {error}"))?;
        if !output.status.success() {
            return Err(format!("`docker {}` failed", args[0].as_ref().display()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn logs(&self, container: &str) -> String {
        let output = self.command(&["logs", "--tail=5", container]).output();
        let output = output.map(|output| [output.stdout, output.stderr].concat());
        let text = output.unwrap_or_else(|error| error.to_string().into());
        String::from_utf8_lossy(&text).trim().to_owned()
    }
}
