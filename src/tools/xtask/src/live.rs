//! Tries Pumpkin on a real controller.

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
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
    run(pumpkin.env("HOME", &home).env("PATH", path))?;
    run(&mut compose(&["down", "--volumes"]))?;
    let image = format!("{project}-controller");
    run(Command::new("nerdctl").args(["image", "rm", &image]))
}
