use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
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
    run(outcome(PROBE).args(["--arg", "companion=true"]))?;
    for example in ["companions", "assets"] {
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
    let id = read(started(PROBE).args(["--arg", "lasts=true"]))?;
    let ended = ends_without_driver(&runs.join(id));
    // Then the machine ends too, or `reap` says that it still found it.
    thread::sleep(Duration::from_mins(2));
    run(&mut pumpkin("reap"))?;
    ended?;
    each_delete_found(&runs)
}

fn ends_without_driver(record: &Path) -> Result<()> {
    // The three minutes that the guide gives, and the time that a platform takes to end a machine.
    const ENDS_WITHIN: Duration = Duration::from_mins(3 + 2);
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
    let id = text(&sandbox["id"]);
    let session = Call::Session(Session {
        settings: &provider["settings"],
        id: id.clone(),
        container: "main".to_owned(),
        command: vec!["/.pumpkin/sandboxd".to_owned(), "--help".to_owned()],
    });
    let session = session.args()?;
    let program = text(&provider["program"]);
    let program = if let Some((_, sha256)) = program.split_once(' ') {
        provider_calls::held(sha256)?
    } else {
        binaries::released()?.join(program)
    };
    let runs = || -> Result<bool> {
        let mut timeout = Command::new("timeout");
        timeout.arg("60").arg(&program).args(&session);
        Ok(timeout.output()?.status.success())
    };
    if !runs()? {
        return Err("a second command in a container that runs failed".into());
    }
    let driver = fs::read_to_string(record.join("driver.pid"))?;
    run(Command::new("kill").args(["-KILL", driver.trim()]))?;
    let by = Deadline::after(ENDS_WITHIN);
    while runs()? {
        if by.remaining().is_none() {
            return Err(format!(
                "sandbox {id} still runs {} minutes after its driver was killed: end a session's \
                 command once its input ends or its connection is dead",
                ENDS_WITHIN.as_secs() / 60
            )
            .into());
        }
        thread::sleep(Duration::from_secs(5));
    }
    Ok(())
}

fn each_delete_found(runs: &Path) -> Result<()> {
    for record in fs::read_dir(runs)? {
        let log = fs::read_to_string(record?.path().join("log.jsonl"))?;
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

/// Runs the example `probe` on a controller that `deploy/containerd` makes from this checkout. If it
/// fails, the controller stays up for a look, until the next check.
pub fn controller() -> Result<()> {
    let checkout = env::current_dir()?;
    let live = checkout.join("target/live");
    if live.exists() {
        fs::remove_dir_all(&live)?;
    }
    binaries::install(&live.join(".pumpkin"))?;

    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let home = live.join("home");
    let config = home.join(".config/pumpkin");
    fs::create_dir_all(&config)?;
    let client = format!("[controllers.lab]\naddress = \"ssh://pumpkin@127.0.0.1:{port}\"\n");
    fs::write(config.join("pumpkin.toml"), client)?;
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
         pumpkin: ../../.pumpkin\n",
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
    // It tries again while the controller starts.
    let mut pumpkin = Command::new(live.join(".pumpkin/bin/pumpkin"));
    pumpkin.args(["run", "--wait", "--controller", "lab"]);
    pumpkin.arg(PROBE);
    run(pumpkin.env("HOME", &home).env("PATH", path))?;
    run(&mut compose(&["down", "--volumes"]))?;
    let image = format!("{project}-controller");
    run(Command::new("nerdctl").args(["image", "rm", &image]))
}
