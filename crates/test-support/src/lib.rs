//! What the tests of more than one of Pumpkin's crates share.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    reason = "a test helper fails the test that calls it"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "nextest bounds each test that calls it"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{fs, io};

use schema::sandbox::{command_stdout, log_dir};
use serde_json::Value;
use stdx::process::Environment;
use stdx::time::{Clock as _, Machine};

pub mod asset;
pub mod edge;
pub mod http;
pub mod relayed;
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

/// The `linux/amd64` single-platform OCI manifest inside [`BUSYBOX`], fully qualified for `ctr`
/// and `containerd::Client`.
pub const BUSYBOX_IMAGE: &str = "docker.io/library/busybox@sha256:66a6306db78bf2dbf3487f293aa8d6990d8e506fdffab9cc43fe422becf886e4";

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

/// Builds `dockerfile` via `buildctl` into containerd under `name` (unpacked), returning its
/// manifest digest.
pub fn build(
    dockerfile: &str,
    context: Option<&Path>,
    contexts: &[(&str, &str)],
    name: &str,
) -> String {
    let scratch = TestDir::new();
    let df_dir = scratch.path().join("df");
    fs::create_dir_all(&df_dir).unwrap();
    fs::write(df_dir.join("Dockerfile"), dockerfile).unwrap();
    let ctx_dir = if let Some(dir) = context {
        dir.to_path_buf()
    } else {
        let empty = scratch.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        empty
    };
    let metadata = scratch.path().join("metadata.json");
    let mut cmd = stdx::process::command("buildctl", Environment::Inherited);
    cmd.args([
        "--addr",
        &buildkit_host(),
        "build",
        "--progress=plain",
        "--frontend=dockerfile.v0",
        "--opt",
        "filename=Dockerfile",
        "--opt",
        "platform=linux/amd64",
        "--opt",
        "image-resolve-mode=local",
        "--local",
        &format!("context={}", ctx_dir.display()),
        "--local",
        &format!("dockerfile={}", df_dir.display()),
        "--output",
        &format!(
            "type=image,name={name},unpack=true,compression=zstd,oci-mediatypes=true,\
             force-compression=true"
        ),
        "--metadata-file",
    ])
    .arg(&metadata);
    for (ctx_name, image) in contexts {
        cmd.args([
            "--opt",
            &format!("context:{ctx_name}=docker-image://{image}"),
        ]);
    }
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
    json["containerimage.digest"].as_str().unwrap().to_owned()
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
    let agent = command_stdout();
    let agent = Path::new(agent.as_str());
    for (whose, dir, kind) in sandbox_dirs(record) {
        let dir = record.join(dir);
        match kind {
            Sandbox::Agent => {
                shown(whose, dir.join(agent));
            }
            // A call's body runs each of its commands with its output in `log/<c>`, its `c`th,
            // under the names the agent's command's has in `log`.
            Sandbox::Job => {
                let name = agent.file_name().unwrap();
                let commands = dir.join(log_dir().as_str());
                for command in 0.. {
                    let stdout = commands.join(command.to_string()).join(name);
                    if !shown(format!("{whose} command {command}'s"), stdout) {
                        break;
                    }
                }
            }
            Sandbox::Lease => {}
        }
    }
    lines
}

/// The kind of sandbox that a directory of a run's record is of.
#[derive(Clone, Copy)]
enum Sandbox {
    Agent,
    Job,
    Lease,
}

/// What `record`, a run's record, keeps of each sandbox, the agent's, each call's, each lease's.
///
/// Its `sandbox.json`, on one line, after whose it is.
///
/// # Panics
///
/// Panics if a job's directory isn't named by its number, or a `sandbox.json` can't be read as
/// JSON.
pub fn sandboxes(record: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for (whose, dir, _) in sandbox_dirs(record) {
        let sandbox = fs::read(record.join(&dir).join("sandbox.json"));
        match sandbox {
            Ok(sandbox) => {
                let sandbox: Value = serde_json::from_slice(&sandbox).unwrap();
                lines.push(format!("{whose} sandbox, {dir}/sandbox.json: {sandbox}"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("{dir}/sandbox.json can't be read: {error}"),
        }
    }
    lines
}

/// Who each sandbox's directory in `record`, a run's record, is of, and the directory, below
/// `record`: the agent's, then each job's, then each lease's, each in the order of their numbers.
fn sandbox_dirs(record: &Path) -> impl Iterator<Item = (String, String, Sandbox)> {
    let numbered = |kind: &'static str, whose: &'static str, sandbox: Sandbox| {
        let entries = fs::read_dir(record.join(kind)).into_iter().flatten();
        let number = |entry: fs::DirEntry| entry.file_name().into_string().unwrap().parse();
        let mut numbers: Vec<u64> = entries
            .map(|entry| number(entry.unwrap()).unwrap())
            .collect();
        numbers.sort_unstable();
        let dir = move |n| (format!("{whose} {n}'s"), format!("{kind}/{n}"), sandbox);
        numbers.into_iter().map(dir)
    };
    let mut agents: Vec<_> = fs::read_dir(record.join("agents"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    agents.sort_unstable();
    agents
        .into_iter()
        .map(|role| {
            (
                format!("agent `{role}`'s"),
                format!("agents/{role}"),
                Sandbox::Agent,
            )
        })
        .chain(numbered("jobs", "job", Sandbox::Job))
        .chain(numbered("leases", "lease", Sandbox::Lease))
}
