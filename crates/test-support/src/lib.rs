//! What the tests of more than one of Pumpkin's crates share.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    reason = "a test helper fails the test that calls it"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use schema::sandbox::{command_stdout, log_dir};
use serde_json::Value;
use stdx::process::Environment;
use stdx::time::{Clock as _, Machine};

pub mod asset;
pub mod edge;
pub mod http;
pub mod relayed;
pub mod sandbox;
pub mod suite;
mod test_dir;
pub mod workflows;

pub use test_dir::TestDir;

/// A complete workflow, in the IR's JSON.
///
/// Its roles are an agent with a model route, the target of its job function `train`, and the
/// target of its final call, in that order. Their images' digests, commands, files, standard
/// input and environment are placeholders, and so are the bodies' files.
pub fn workflow() -> Value {
    serde_json::from_str(include_str!("workflow.json")).unwrap()
}

/// [`workflow`] with its agent's model route removed, so that a run of it needs no upstream.
pub fn unrouted() -> Value {
    let mut ir = workflow();
    ir["roles"][0]["runtime"]["agent"]
        .as_object_mut()
        .unwrap()
        .remove("egress");
    ir
}

/// How long a test waits for what only a test that hangs never sees, so no outcome rests on it.
pub const HUNG: Duration = Duration::from_secs(60);

/// A request's deadline, [`HUNG`] from now, as a time on [`Machine`].
pub fn hung() -> Duration {
    Machine.now() + HUNG
}

/// The files and empty directories below `dir`, by their paths from it, sorted, each executable
/// file marked `*`.
pub fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let mut lines = Vec::new();
    for name in names {
        let path = dir.join(&name);
        let metadata = fs::metadata(&path).unwrap();
        if metadata.is_dir() {
            let below = files(&path);
            if below.is_empty() {
                lines.push(format!("{name}/"));
            }
            lines.extend(below.iter().map(|below| format!("{name}/{below}")));
        } else if metadata.permissions().mode() & 0o100 != 0 {
            lines.push(format!("{name}*"));
        } else {
            lines.push(name);
        }
    }
    lines
}

/// A shell function, `ctl`, that runs `sandboxctl` with its arguments. It prints the command line
/// and its exit status, then what it printed, indented.
pub const CTL: &str = r#"
    ctl() { out=$(sandboxctl "$@" 2>&1); echo "\$ sandboxctl $*: exit $?"; [ -z "$out" ] || echo "  $out"; }"#;

/// A small public image, pinned by the digest of its index, that the tests' images build on.
pub const BUSYBOX: &str =
    "busybox@sha256:bdf57e528e45e4433820e045b29b4597825a1c9e38353532d90a01445013f82e";

/// Containerd Unix socket path used by live tests (`PUMPKIN_CONTAINERD_SOCKET` or default).
pub fn containerd_socket() -> PathBuf {
    std::env::var_os("PUMPKIN_CONTAINERD_SOCKET")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || PathBuf::from("/run/containerd/containerd.sock"),
            PathBuf::from,
        )
}

/// Containerd namespace used by live tests (`PUMPKIN_CONTAINERD_NAMESPACE` or `"pumpkin"`).
pub fn containerd_namespace() -> String {
    std::env::var("PUMPKIN_CONTAINERD_NAMESPACE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "pumpkin".to_owned())
}

/// BuildKit daemon address used by live tests (`PUMPKIN_BUILDKIT_HOST` or default Unix socket).
pub fn buildkit_host() -> String {
    std::env::var("PUMPKIN_BUILDKIT_HOST")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unix:///run/buildkit/buildkitd.sock".to_owned())
}

/// `ctr`, pinned to [`containerd_socket`] and [`containerd_namespace`].
pub fn ctr() -> Command {
    let mut cmd = stdx::process::command("ctr", Environment::Only(&["HOME", "PATH"]));
    cmd.arg("--address")
        .arg(containerd_socket())
        .arg("--namespace")
        .arg(containerd_namespace());
    cmd
}

/// The static `sandboxd` that `PUMPKIN_SANDBOXD` names, by its canonical path.
pub fn sandboxd() -> PathBuf {
    let Some(sandboxd) = std::env::var_os("PUMPKIN_SANDBOXD") else {
        panic!(
            "`PUMPKIN_SANDBOXD` is unset: run the ignored tests with `cargo xtask live \
             containerd`, which builds sandboxd and sets it"
        );
    };
    PathBuf::from(sandboxd).canonicalize().unwrap()
}

/// The standard outputs that `record`, a run's record, holds, each after a line naming whose it is.
///
/// The agent's command's, then each call's commands', in the order of the jobs' numbers and then
/// of the commands'; not a lease's commands', whose log entries hold their ends. An output that
/// can't be read as UTF-8 is left out, and ends its call's list.
///
/// # Panics
///
/// Panics if a job's directory isn't named by its number.
pub fn standard_outputs(record: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let mut shown = |whose: String, stdout: PathBuf| {
        let Ok(stdout) = fs::read_to_string(stdout) else {
            return false;
        };
        lines.push(format!("{whose} standard output:"));
        lines.extend(stdout.lines().map(str::to_owned));
        true
    };
    let stdout = command_stdout();
    let agent = Path::new(stdout.as_str());
    let mut agents: Vec<_> = fs::read_dir(record.join("agents"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    agents.sort_unstable();
    for role in agents {
        shown(
            format!("agent `{role}`'s"),
            record.join("agents").join(role).join(agent),
        );
    }
    let mut jobs: Vec<u64> = fs::read_dir(record.join("jobs"))
        .into_iter()
        .flatten()
        .map(|entry| {
            entry
                .unwrap()
                .file_name()
                .into_string()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    jobs.sort_unstable();
    let name = agent.file_name().unwrap();
    for job in jobs {
        let commands = record.join(format!("jobs/{job}")).join(log_dir().as_str());
        for command in 0.. {
            let stdout = commands.join(command.to_string()).join(name);
            if !shown(format!("job {job}'s command {command}'s"), stdout) {
                break;
            }
        }
    }
    lines
}
