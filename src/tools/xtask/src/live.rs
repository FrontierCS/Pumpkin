//! Tries Pumpkin on a real controller.

use std::net::TcpListener;
use std::process::Command;
use std::{env, fs};

use crate::{Result, binaries, run};

/// Runs the smoke task on a controller that `deploy/containerd` makes from this checkout. If it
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
    fs::create_dir_all(config.join("ssh"))?;
    let client = format!("[controllers.lab.ssh]\naddress = \"127.0.0.1:{port}\"\n");
    fs::write(config.join("pumpkin.toml"), client)?;
    let mut keygen = Command::new("ssh-keygen");
    keygen.args(["-q", "-t", "ed25519", "-N", "", "-f"]);
    run(keygen.arg(config.join("ssh/key")))?;
    let key = fs::read_to_string(config.join("ssh/key.pub"))?;

    run(Command::new("cp")
        .args(["--recursive", "deploy"])
        .arg(&live))?;
    let deploy = live.join("deploy/containerd");
    let conf = deploy.join("conf");
    fs::create_dir_all(&conf)?;
    fs::copy(deploy.join("settings.toml"), conf.join("settings.toml"))?;
    fs::write(conf.join("members"), format!("smoke {key}"))?;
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
    pumpkin.arg("src/tools/xtask/src/live/smoke/task.star");
    run(pumpkin.env("HOME", &home))?;
    run(&mut compose(&["down", "--volumes"]))?;
    let image = format!("{project}-controller");
    run(Command::new("nerdctl").args(["image", "rm", &image]))
}
