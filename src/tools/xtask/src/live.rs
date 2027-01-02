use std::ffi::OsString;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{env, fs, process, thread};

use provider_calls::{Call, Session};
use serde_json::Value;
use stdx::Deadline;

use crate::{Result, binaries, read, run};

const PROBE: &str = "docs/examples/probe/task.star";

pub fn provider(config: &Path) -> Result<()> {
    let config = config.canonicalize()?;
    let checkout = env::current_dir()?;
    let install = checkout.join(".pumpkin");
    binaries::install(&install)?;
    let runs = checkout.join(format!("target/live-provider/{}", process::id()));
    fs::create_dir_all(&runs)?;
    let pumpkin = |command: &str| {
        let mut pumpkin = Command::new(install.join("bin/pumpkin"));
        pumpkin.args([command, "--runs"]).arg(&runs);
        pumpkin
    };
    let started = |task: &str| {
        let mut run = pumpkin("run");
        run.arg("--config").arg(&config).arg(task);
        run
    };
    let outcome = |task: &str| {
        let mut run = started(task);
        run.args(["--wait", "--outcome"]);
        run
    };
    run(&mut outcome("docs/examples/hello/task.star"))?;
    // A provider may offer none.
    let mut check = Command::new(install.join("bin/pumpkin"));
    check.args(["check", PROBE, "--arg", "companion=true", "--config"]);
    let companions = check.arg(&config).output()?.status.success();
    run(outcome(PROBE).args(["--arg", &format!("companion={companions}")]))?;
    let held: &[&str] = if companions {
        &["companions", "assets"]
    } else {
        eprintln!(
            "No class of {} offers companions, so none is tried.",
            config.display()
        );
        &["assets"]
    };
    for example in held {
        let outcome = read(&mut outcome(&format!("docs/examples/{example}/task.star")))?;
        let outcome: Value = serde_json::from_str(&outcome)?;
        let values = &outcome["verdict"]["result"]["values"];
        let value = |name: &str| {
            let values = values.as_array().into_iter().flatten();
            let mut named = values.filter(|value| value["name"] == name);
            named.next().map(|value| value["value"].clone())
        };
        if value("held").is_none() || value("held") != value("of") {
            return Err(format!("the example `{example}` failed: {values:#}").into());
        }
    }
    let lasts = || read(started(PROBE).args(["--arg", "lasts=true"]));
    let (killed, kept) = (lasts()?, lasts()?);
    let ended = ends_without_driver(&runs.join(killed), &runs.join(&kept));
    run(pumpkin("cancel").arg(kept))?;
    // Then the machine ends too, or `reap` says that it still found it.
    thread::sleep(Duration::from_mins(2));
    run(&mut pumpkin("reap"))?;
    ended?;
    each_delete_found(&runs)
}

fn ends_without_driver(killed: &Path, kept: &Path) -> Result<()> {
    // A platform takes time to notice, and to end a machine.
    const ENDS_WITHIN: Duration = Duration::from_mins(5);
    let (ends, lasts) = (
        RunsCommands::in_agent(killed)?,
        RunsCommands::in_agent(kept)?,
    );
    if !(ends.still()? && lasts.still()?) {
        return Err("a second command in a container that runs failed".into());
    }
    let driver = fs::read_to_string(killed.join("driver.pid"))?;
    run(Command::new("kill").args(["-KILL", driver.trim()]))?;
    let by = Deadline::after(ENDS_WITHIN);
    let mut seen_gone = 0;
    while seen_gone < 3 {
        if by.remaining().is_none() {
            return Err(format!(
                "the sandbox of {} still runs {} minutes after its driver was killed, or no command \
                 runs in that of {} either: end a session's command once its input ends",
                killed.display(),
                ENDS_WITHIN.as_secs() / 60,
                kept.display()
            )
            .into());
        }
        // A command may fail for want of a connection too, and then so does the other.
        seen_gone = if !ends.still()? && lasts.still()? {
            seen_gone + 1
        } else {
            0
        };
        thread::sleep(Duration::from_secs(5));
    }
    Ok(())
}

/// Runs a command in the sandbox of a run's agent, as its provider's `session`.
struct RunsCommands {
    program: PathBuf,
    session: [String; 2],
}

impl RunsCommands {
    fn in_agent(record: &Path) -> Result<Self> {
        let by = Deadline::after(Duration::from_mins(10));
        let log = || fs::read_to_string(record.join("log.jsonl")).unwrap_or_default();
        while !log().contains("agent_started") {
            if by.remaining().is_none() {
                return Err("the probe's agent didn't start in 10 minutes".into());
            }
            thread::sleep(Duration::from_secs(1));
        }
        let read =
            |path| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(record.join(path))?)?) };
        let (sandbox, providers) = (read("agents/agent/sandbox.json")?, read("provider.json")?);
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let provider = &providers["providers"][text(&sandbox["provider"])]["report"];
        let mut settings = provider["settings"].clone();
        for (setting, path) in provider["files"].as_object().into_iter().flatten() {
            settings[setting] = path.clone();
        }
        let session = Call::Session(Session {
            settings,
            id: text(&sandbox["id"]),
            container: "main".to_owned(),
            command: vec!["/.pumpkin/sandboxd".to_owned(), "--help".to_owned()],
        });
        let sha256 = text(&provider["sha256"]);
        let programs = record.with_file_name(".programs");
        Ok(Self {
            program: programs.join(sha256.trim_start_matches("sha256:")),
            session: session.args()?,
        })
    }

    fn still(&self) -> Result<bool> {
        let mut timeout = Command::new("timeout");
        timeout.arg("60").arg(&self.program).args(&self.session);
        // As Pumpkin never gives a session a file, such as `/dev/null`.
        timeout.stdin(Stdio::piped());
        Ok(timeout.output()?.status.success())
    }
}

fn each_delete_found(runs: &Path) -> Result<()> {
    for record in fs::read_dir(runs)? {
        let record = record?.path();
        if record.ends_with(".programs") {
            continue;
        }
        let log = fs::read_to_string(record.join("log.jsonl"))?;
        for line in log.lines() {
            // The last line of a killed driver may be cut short.
            let line: Value = serde_json::from_str(line).unwrap_or_default();
            let event = &line["event"];
            if event["kind"] == "sandbox_deleted" && event.get("found") == Some(&Value::Null) {
                return Err(format!(
                    "the delete of {} found nothing, though the sandbox ran: look for it by the name or \
                     label that the create gives it, and in the same place",
                    event["id"]
                )
                .into());
            }
        }
    }
    Ok(())
}

/// Runs the example `probe` on a controller that `deploy/containerd` makes from this checkout: on
/// its containerd, and then on Docker there, by a provider that the member brings. If one fails,
/// the controller stays up for a look, until the next check.
pub fn controller() -> Result<()> {
    let checkout = env::current_dir()?;
    let live = checkout.join("target/live");
    if live.exists() {
        fs::remove_dir_all(&live)?;
    }
    binaries::install(&live.join(".pumpkin"))?;
    // For the program that the member brings.
    let docker = binaries::released()?.join("pumpkin-docker");
    fs::copy(docker, live.join(".pumpkin/bin/pumpkin-docker"))?;

    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let home = live.join("home");
    fs::create_dir_all(&home)?;
    // Beside the launcher, as a team commits it.
    let config = live.join("pumpkin.toml");
    let client = format!("[controllers.lab]\naddress = \"ssh://pumpkin@127.0.0.1:{port}\"\n");
    fs::write(&config, &client)?;
    let (key, path) = ssh(&home)?;

    run(Command::new("cp")
        .args(["--recursive", "deploy"])
        .arg(&live))?;
    let deploy = live.join("deploy/containerd");
    let conf = deploy.join("conf");
    fs::create_dir_all(&conf)?;
    fs::copy(deploy.join("settings.toml"), conf.join("settings.toml"))?;
    fs::write(conf.join("members"), format!("probe {key}"))?;
    // In place of the release that the Dockerfile downloads.
    fs::write(
        deploy.join("live.yaml"),
        "services:\n  controller:\n    build:\n      additional_contexts:\n        \
         pumpkin: ../../.pumpkin\n    volumes:\n      - docker:/var/lib/docker\nvolumes:\n  docker:\n",
    )?;
    // One for each checkout, as several may run this check at once.
    let name = checkout.file_name().unwrap_or_default().to_string_lossy();
    // Compose takes no other character.
    let taken = |c: &char| c.is_ascii_alphanumeric() || "-_".contains(*c);
    let name: String = name.to_lowercase().chars().filter(taken).collect();
    let project = format!("pumpkin-live-{name}");
    let compose = |args: &[&str]| {
        let mut nerdctl = Command::new("nerdctl");
        nerdctl.args(["compose", "--project-name", &project]);
        nerdctl.args(["--file", "compose.yaml", "--file", "live.yaml"]);
        nerdctl.args(args).current_dir(&deploy);
        nerdctl.env("PUMPKIN_PORT", format!("127.0.0.1:{port}"));
        nerdctl
    };
    run(&mut compose(&["down", "--volumes"]))?;
    run(&mut compose(&["up", "--detach", "--build"]))?;
    let probed = || {
        let mut pumpkin = Command::new(live.join(".pumpkin/bin/pumpkin"));
        pumpkin.args(["run", "--wait", PROBE]);
        run(pumpkin.env("HOME", &home).env("PATH", &path))
    };
    // It tries again while the controller starts.
    probed()?;
    let on_docker = brought(&format!("{project}-controller-1"))?;
    fs::write(conf.join("settings.toml"), REMOTE)?;
    fs::write(config, format!("{client}{on_docker}"))?;
    fs::write(live.join("program"), PROGRAM)?;
    fs::write(home.join("login"), "the member's")?;
    probed()?;
    run(&mut compose(&["down", "--volumes"]))?;
    let image = format!("{project}-controller");
    run(Command::new("nerdctl").args(["image", "rm", &image]))
}

/// A member's public key in `home`, and the `PATH` by which `ssh` uses it alone.
fn ssh(home: &Path) -> Result<(String, OsString)> {
    let mut keygen = Command::new("ssh-keygen");
    keygen.args(["-q", "-t", "ed25519", "-N", "", "-f"]);
    run(keygen.arg(home.join("key")))?;
    let key = fs::read_to_string(home.join("key.pub"))?;
    // `ssh` finds its configuration by the user, not by `HOME`, and the user's own stays as it is.
    let ssh = format!(
        "#!/bin/sh\nexec /usr/bin/ssh -F /dev/null -i '{home}/key' -o IdentitiesOnly=yes \
         -o UserKnownHostsFile='{home}/known_hosts' -o StrictHostKeyChecking=accept-new \"$@\"\n",
        home = home.display()
    );
    let bin = home.join("bin");
    fs::create_dir(&bin)?;
    fs::write(bin.join("ssh"), ssh)?;
    fs::set_permissions(bin.join("ssh"), fs::Permissions::from_mode(0o755))?;
    let path = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths([bin].into_iter().chain(env::split_paths(&path)))?;
    Ok((key, path))
}

/// The controller's settings in place of containerd's, by which it has no provider of its own.
const REMOTE: &str = r#"envelope = "4.0"

[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.here]
address = "localhost:5000"
"#;

/// Checks that the member's file has come along, and leaves the rest to `pumpkin-docker`.
const PROGRAM: &str = r#"#!/bin/sh
login=$(echo "$2" | sed 's/.*"login":"\([^"]*\)".*/\1/')
if [ "$(cat "$login")" != "the member's" ]; then
    echo "the member's file isn't at $login" >&2
    exit 1
fi
exec /opt/pumpkin/bin/pumpkin-docker "$1" "$(echo "$2" | sed 's/,"login":"[^"]*"//')"
"#;

/// Starts Docker and a registry on the controller in `container`. Returns the table of a provider
/// there, for the member's configuration.
fn brought(container: &str) -> Result<String> {
    let there = |script: &str| {
        let mut nerdctl = Command::new("nerdctl");
        nerdctl.args(["exec", container, "sh", "-o", "errexit", "-c", script]);
        nerdctl
    };
    run(&mut there(
        "apt-get update
         DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends \\
             docker.io docker-registry
         printf '%s\\n' 'version: 0.1' 'http: { addr: \"localhost:5000\" }' \\
             'storage: { filesystem: { rootdirectory: /var/lib/docker-registry } }' \\
             > /etc/docker/registry/config.yml
         systemctl start docker docker-registry
         chgrp pumpkin /run/docker.sock",
    ))?;
    let daemon = read(&mut there("docker info --format '{{.ID}}'"))?;
    Ok(format!(
        r#"
[controllers.lab.providers.box.program]
program = "./program"
images = {{ registry = "here", repository = "pumpkin/roles" }}
settings = {{ daemon = "{daemon}" }}
files = {{ login = "~/login" }}
companions = true
classes.small = {{ cpu_millis = 4000, memory_bytes = 4294967296, startup_seconds = 120 }}
"#
    ))
}
