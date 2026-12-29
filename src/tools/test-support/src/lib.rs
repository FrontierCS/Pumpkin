#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{fs, io};

use carrier::{Carried, Pending, Sockets, Wait};
use gateway::{Arrival, Session};
use placement::{Classes, Offer, Policy};
use process::Environment;
use schema::ir::Name;
use schema::sandbox::{SOCKET_NAME, command_stdout, log_dir};
use schema::workflow::{Class, OpPayloadLimit};
use serde::Serialize;
use serde_json::Value;
use stdx::time::{Clock as _, Machine};

pub mod asset;
pub mod edge;
pub mod http;
pub mod relayed;
pub mod suite;
mod test_dir;
pub mod workflows;

pub use test_dir::TestDir;

/// `message` and `body` as one frame of the sandbox protocol.
pub fn encoded(message: &impl Serialize, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    schema::frame::write(&mut frame, message, body)?;
    Ok(frame)
}

/// A provider that can declare any class and imposes no additional limits.
pub fn declared(classes: &BTreeMap<Name, Class>) -> Offer<'_> {
    Offer {
        classes,
        policy: Policy {
            classes: Classes::Configurable(|_, _| true),
            resources: None,
            companions: None,
            asset_path: None,
        },
    }
}

pub fn workflow() -> Value {
    serde_json::from_str(include_str!("workflow.json")).unwrap()
}

pub fn unrouted() -> Value {
    let mut ir = workflow();
    ir["roles"][0]["runtime"]["agent"]
        .as_object_mut()
        .unwrap()
        .remove("egress");
    ir
}

pub const HUNG: Duration = Duration::from_secs(60);

pub fn hung() -> Duration {
    Machine.now() + HUNG
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SessionOptions {
    pub ops: Option<OpPayloadLimit>,
    pub models: bool,
}

pub fn open(
    meeting: Pending,
    by: Duration,
    options: SessionOptions,
) -> io::Result<(Session<Machine>, Receiver<Arrival>)> {
    let left = || stdx::time::left(&Machine, by);
    let unstopped = || false;
    let wait = Wait {
        left: &left,
        stopped: &unstopped,
    };
    let carried = meeting.connect(wait)?;
    let (sender, arrivals) = mpsc::channel();
    let session = Session::open(
        carried,
        (&Machine, by),
        options.ops,
        options.models,
        sender,
        |a| a,
        || false,
    )?;
    Ok((session, arrivals))
}

pub fn carried_pair() -> (Carried, UnixStream) {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = test_dir::checkout_root().join(format!("p-{}-{seq}", std::process::id()));
    let sockets = Sockets::create(dir).unwrap();
    let name = Name::try_from("peer".to_owned()).unwrap();
    let (dial, pending) = sockets.issue(&name).unwrap();
    let peer = UnixStream::connect(dial.dir.join(SOCKET_NAME)).unwrap();
    let left = || Some(HUNG);
    let unstopped = || false;
    let carried = pending
        .connect(Wait {
            left: &left,
            stopped: &unstopped,
        })
        .unwrap();
    (carried, peer)
}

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

pub const CTL: &str = r#"
    ctl() { out=$(sandboxctl "$@" 2>&1); echo "\$ sandboxctl $*: exit $?"; [ -z "$out" ] || echo "  $out"; }"#;

pub const BUSYBOX: &str =
    "busybox@sha256:bdf57e528e45e4433820e045b29b4597825a1c9e38353532d90a01445013f82e";

pub const BUSYBOX_IMAGE: &str = "docker.io/library/busybox@sha256:66a6306db78bf2dbf3487f293aa8d6990d8e506fdffab9cc43fe422becf886e4";

#[expect(
    clippy::disallowed_methods,
    reason = "nextest gives a test no arguments of whoever runs it"
)]
fn given(variable: &str, default: &str) -> String {
    let given = std::env::var(variable).ok();
    given
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

pub fn containerd_socket() -> PathBuf {
    given(
        "PUMPKIN_CONTAINERD_SOCKET",
        "/run/containerd/containerd.sock",
    )
    .into()
}

pub fn containerd_namespace() -> String {
    given("PUMPKIN_CONTAINERD_NAMESPACE", "pumpkin")
}

pub fn buildkit_host() -> String {
    given(
        "PUMPKIN_BUILDKIT_HOST",
        "unix:///run/buildkit/buildkitd.sock",
    )
}

pub fn ctr() -> Command {
    let mut cmd = process::command("ctr", Environment::Only(&["HOME", "PATH"]));
    cmd.arg("--address")
        .arg(containerd_socket())
        .arg("--namespace")
        .arg(containerd_namespace());
    cmd
}

pub fn sandboxd() -> PathBuf {
    let built = Path::new(env!("PUMPKIN_EMBEDDED")).join("release/sandboxd");
    built.canonicalize().unwrap_or_else(|error| {
        panic!(
            "{} can't be found ({error}): run the ignored tests with `cargo xtask live \
             containerd`, which builds it",
            built.display()
        )
    })
}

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

#[derive(Clone, Copy)]
enum Sandbox {
    Agent,
    Job,
    Lease,
}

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
