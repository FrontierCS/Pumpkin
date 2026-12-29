#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use carrier::Sockets;
use expect_test::{Expect, expect};
use gateway::{Arrival, Process, Put};
use process::Environment;
use schema::frame;
use schema::frame::MAX_BODY_BYTES;
use schema::ir::{AbsolutePath, Argv, Env, EnvVar, Name};
use schema::sandbox::tree::Limits;
use schema::sandbox::{
    Admission, Entry, ExitStatus, FromSandbox, Launch, RelativePath, Root, SANDBOXD_GIVEN,
    SANDBOXD_GRANT, SANDBOXD_PATH, SOCKET_NAME, SocketDial, ToSandbox, dir_mode, file_mode,
    read_admission, read_hello,
};
use serde_json::json;
use stdx::Deadline;
use stdx::time::Machine;
use test_support::{HUNG, TestDir, hung};

type Session = gateway::Session<Machine>;

const PATH_ONLY: Environment = Environment::Only(&["PATH"]);

const TOOLS: [&str; 7] = ["sh", "env", "sleep", "chmod", "mkdir", "wc", "cp"];

const PROBE: &str = "#!/bin/sh\nenv > \"$0.env\"\nexit 1\n";

const GRANT: &str = "00112233445566778899aabbccddeeff";

struct Sandbox {
    root: PathBuf,
    path: OsString,
    sockets: Sockets,
    session: Session,
    arrivals: Receiver<Arrival>,
    sandboxd: Child,
    commands: Cell<u32>,
    dir: TestDir,
}

impl Sandbox {
    fn start() -> Self {
        let dir = TestDir::new();
        // Without symbolic links, as the kernel names the working directories that `processes`
        // finds the sandbox's processes by.
        let root = fs::canonicalize(dir.path()).unwrap();
        let path = tools(&root);
        let sockets = Sockets::create(root.join("sockets")).unwrap();
        let name = Name::try_from("sandbox".to_owned()).unwrap();
        let (SocketDial { dir: dialed }, meeting) = sockets.issue(&name).unwrap();
        let mut sandboxd = process::command(env!("CARGO_BIN_EXE_sandboxd"), PATH_ONLY);
        sandboxd.arg(dialed.join(SOCKET_NAME)).env("PATH", &path);
        sandboxd.envs(SANDBOXD_GIVEN.map(|name| (name, GRANT)));
        let sandboxd = sandboxd.spawn().unwrap();
        let (mut session, arrivals) =
            test_support::open(meeting, hung(), test_support::SessionOptions::default()).unwrap();
        let dirs = ["in", "out", "home", "log"].map(relative);
        session
            .put(
                &absolute(&root),
                dirs.map(|dir| Put::Dir(dir, dir_mode())),
                hung(),
            )
            .unwrap();
        Self {
            root,
            path,
            sockets,
            session,
            arrivals,
            sandboxd,
            commands: Cell::new(0),
            dir,
        }
    }

    fn socket(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn exit(&self, process: Process, wait: Duration) -> Option<ExitStatus> {
        match self.arrivals.recv_timeout(wait) {
            Ok(Arrival::Exited {
                process: exited,
                status,
            }) if exited == process => Some(status),
            Err(RecvTimeoutError::Timeout) => None,
            arrived => panic!("the exit of {process:?} was to arrive, not {arrived:?}"),
        }
    }

    fn at(&self, relative: &str) -> AbsolutePath {
        absolute(&self.root.join(relative))
    }

    fn sh(&self, script: &str, env: &[&str]) -> Launch {
        let n = self.commands.get() + 1;
        self.commands.set(n);
        let env = env
            .iter()
            .map(|var| EnvVar::try_from((*var).to_owned()).unwrap());
        Launch {
            argv: Argv::try_from(["sh", "-c", script].map(str::to_owned).to_vec()).unwrap(),
            env: Env::try_from(env.collect::<Vec<_>>()).unwrap(),
            cwd: self.at("home"),
            stdin: None,
            stdout: self.at(&format!("log/{n}.stdout")),
            stderr: self.at(&format!("log/{n}.stderr")),
        }
    }

    fn collect(&mut self, dir: &str) -> Result<Vec<String>, String> {
        let collected = self.root.join("collected");
        fs::create_dir_all(&collected).unwrap();
        let limits = Limits {
            bytes: 4 << 20,
            entries: 100,
        };
        let into = collected.join(dir.replace('/', "-"));
        let outcome = self.session.collect(&self.at(dir), &into, limits, hung());
        outcome.map_err(|error| self.show(&error))?;
        let mut lines = Vec::new();
        self.list(&collected, &into, &mut lines);
        Ok(lines)
    }

    fn list(&self, base: &Path, dir: &Path, lines: &mut Vec<String>) {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        if paths.is_empty() {
            lines.push(format!("{}/", dir.strip_prefix(base).unwrap().display()));
        }
        for path in paths {
            if path.is_dir() {
                self.list(base, &path, lines);
            } else {
                let name = path.strip_prefix(base).unwrap().display();
                let contents = match String::from_utf8(fs::read(&path).unwrap()) {
                    Ok(text) => self.show(&text.trim_end()),
                    Err(bytes) => format!("{} bytes", bytes.as_bytes().len()),
                };
                lines.push(format!("{name}: {contents}"));
            }
        }
    }

    fn show(&self, text: &dyn std::fmt::Display) -> String {
        text.to_string()
            .replace(self.root.to_str().unwrap(), "$ROOT")
    }

    fn sandboxd(&self, args: &[&OsStr], env: &[(&str, &OsStr)]) -> Child {
        sandboxd(&self.path, args, env)
    }
}

fn absolute(path: &Path) -> AbsolutePath {
    AbsolutePath::try_from(path.to_str().unwrap().to_owned()).unwrap()
}

fn relative(path: &str) -> RelativePath {
    RelativePath::try_from(path.to_owned()).unwrap()
}

fn tools(dir: &Path) -> OsString {
    let path = env::var_os("PATH").unwrap();
    let bin = dir.join("bin");
    fs::create_dir(&bin).unwrap();
    for name in TOOLS {
        let Some(tool) = (env::split_paths(&path).map(|dir| dir.join(name))).find(|t| t.is_file())
        else {
            panic!("`{name}` isn't on PATH: install it");
        };
        symlink(tool, bin.join(name)).unwrap();
    }
    let probe = bin.join("nvidia-smi");
    fs::write(&probe, PROBE).unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
    bin.into_os_string()
}

fn unlistened() -> SocketAddrV4 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port());
    // A child that another test spawns holds a copy of each descriptor until it executes its
    // program, which keeps a dropped listener listening, so a dial there would meet it, then a
    // reset, and a listen there would fail. Shut down for reads, a listener stops listening and
    // frees its port, in every copy, at once.
    // Another process may take the freed port before `sandboxd` binds it, a race left as known.
    let socket = TcpStream::from(OwnedFd::from(listener));
    socket.shutdown(Shutdown::Read).unwrap();
    address
}

fn processes(root: &Path, timeout: Duration, done: impl Fn(&[u32]) -> bool) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        // A process may exit between being listed and being looked at, and a zombie has no working
        // directory.
        let found: Vec<u32> = fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let pid = entry.file_name().to_str()?.parse().ok()?;
                let cwd = fs::read_link(entry.path().join("cwd")).ok()?;
                cwd.starts_with(root).then_some(pid)
            })
            .collect();
        if done(&found) || Instant::now() >= deadline {
            return found;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn exited(sandboxd: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = sandboxd.try_wait().unwrap() {
            return status;
        }
        thread::sleep(Duration::from_millis(10));
    }
    sandboxd.kill().unwrap();
    sandboxd.wait().unwrap();
    panic!("sandboxd ran on 10 s after its session ended: it should exit with the session");
}

fn check(scenario: impl FnOnce(&mut Sandbox) -> Vec<String>, expect: &Expect) {
    let mut sandbox = Sandbox::start();
    let mut lines = scenario(&mut sandbox);
    lines.extend(sandbox.end());
    expect.assert_eq(&lines.join("\n"));
}

impl Sandbox {
    fn end(self) -> Vec<String> {
        let mut lines = Vec::new();
        let Self {
            root,
            sockets,
            session,
            arrivals,
            path: _,
            mut sandboxd,
            commands: _,
            dir,
        } = self;
        drop(session);
        drop(sockets);
        lines.extend(
            arrivals
                .try_iter()
                .map(|arrival| format!("then {arrival:?}")),
        );
        lines.push(format!("sandboxd: {}", exited(&mut sandboxd)));
        let left = processes(&root, HUNG, <[u32]>::is_empty);
        lines.push(format!("left running: {}", left.len()));
        if !left.is_empty() {
            // `kill` fails for any that exited meanwhile, which is as good as killed.
            let pids = left.iter().map(u32::to_string);
            process::command("kill", PATH_ONLY)
                .args(["--signal", "KILL"])
                .args(pids)
                .status()
                .unwrap();
        }
        drop(dir);
        lines
    }
}

#[test]
fn puts_runs_and_collects() {
    check(
        put_run_collect,
        &expect![[r#"
            exited: Code(3)
            out/empty/
            out/evidence/payload: 2109497 bytes
            out/result.json: {"bytes": 2109497}
            payload collected intact: true
            log/1.stderr: warning
            log/1.stdout: home=/pumpkin/home mode=train path=/usr/bin:/bin in $ROOT/home
            the command was given: []
            the probe for GPUs was given: []
            then Ended { reason: "the owner dropped the session" }
            sandboxd: exit status: 0
            left running: 0"#]],
    );
}

fn put_run_collect(sandbox: &mut Sandbox) -> Vec<String> {
    let (dir, payload) = (relative("in/payload"), relative("in/payload/raw"));
    let raw = pattern(2 * MAX_BODY_BYTES + 12345);
    let root = absolute(&sandbox.root);
    let put = [
        Put::Dir(dir, dir_mode()),
        Put::File(payload, file_mode(), &raw),
    ];
    sandbox.session.put(&root, put, hung()).unwrap();
    let script = r#"
        printf '{"bytes": %s}' "$(wc --bytes < ../in/payload/raw)" > ../out/result.json
        mkdir ../out/evidence && cp ../in/payload/raw ../out/evidence/payload
        chmod 6755 ../out/evidence/payload
        mkdir ../out/empty
        echo "home=$HOME mode=$MODE path=$PATH in $(pwd)"
        env > ../command.env
        echo warning >&2
        exit 3"#;
    let launch = sandbox.sh(
        script,
        &["HOME=/pumpkin/home", "MODE=train", "PATH=/usr/bin:/bin"],
    );
    let command = sandbox.session.start(launch, hung()).unwrap();
    let exited = sandbox.exit(command, Duration::from_secs(10)).unwrap();
    let mut lines = vec![format!("exited: {exited:?}")];
    sandbox.session.freeze(hung()).unwrap();
    lines.extend(sandbox.collect("out").unwrap());
    let kept = sandbox.root.join("collected/out/evidence/payload");
    let intact = fs::read(&kept).unwrap() == raw;
    lines.push(format!("payload collected intact: {intact}"));
    let mode = fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o6000, 0, "a role was to plant no set-user-ID file");
    lines.extend(sandbox.collect("log").unwrap());
    let ran = [
        ("the command", "command.env"),
        ("the probe for GPUs", "bin/nvidia-smi.env"),
    ];
    for (program, env) in ran {
        let env = fs::read_to_string(sandbox.root.join(env)).unwrap();
        let given: Vec<&str> = (env.lines())
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .filter(|name| SANDBOXD_GIVEN.contains(name))
            .collect();
        lines.push(format!("{program} was given: {given:?}"));
    }
    lines
}

// So that a frame lost, repeated or out of order shows.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|n| u8::try_from(n % 251).unwrap()).collect()
}

#[test]
fn freezing() {
    check(
        |sandbox| {
            // The shell and both sleeps, so that freezing finds each of them to kill.
            let launch = sandbox.sh("sleep 60 & sleep 60 & wait", &[]);
            let group = sandbox.session.start(launch, hung()).unwrap();
            let timeout = Duration::from_secs(10);
            let running = processes(&sandbox.root, timeout, |found| found.len() == 3);
            sandbox.session.freeze(hung()).unwrap();
            let exited = sandbox.exit(group, Duration::ZERO);
            let mut lines = vec![
                format!("running before freezing: {}", running.len()),
                format!("exited when frozen: {exited:?}"),
            ];
            let after = sandbox.session.start(sandbox.sh("true", &[]), hung());
            lines.push(format!("start after freezing: {}", after.unwrap_err()));
            lines
        },
        &expect![[r#"
            running before freezing: 3
            exited when frozen: Some(Signal(9))
            start after freezing: the sandbox is frozen: start commands before freezing it
            then Ended { reason: "the owner dropped the session" }
            sandboxd: exit status: 0
            left running: 0"#]],
    );
}

#[test]
fn full_sandbox() {
    check(
        |sandbox| {
            let launch = sandbox.sh("exec sleep 60", &[]);
            let sleep = sandbox.session.start(launch, hung()).unwrap();
            fs::write(sandbox.root.join("out/kept"), "kept").unwrap();
            // `sandboxd`'s own limit on its user's processes stands in for the sandbox's: either
            // fails a new process or thread alike.
            let pid = sandbox.sandboxd.id().to_string();
            let limited = process::command("prlimit", PATH_ONLY)
                .args(["--pid", &pid, "--nproc=1"])
                .status()
                .unwrap_or_else(|error| {
                    panic!("`prlimit` didn't run: {error}: install util-linux, which has it")
                });
            assert!(limited.success(), "`prlimit` failed: {limited}");
            let started = sandbox.session.start(sandbox.sh("true", &[]), hung());
            let started = started.map(|_| ());
            assert!(
                started.is_err(),
                "a command started past a limit of 1 process: run the test as a user the kernel \
                 holds to it, not root, and without `CAP_SYS_RESOURCE` or `CAP_SYS_ADMIN`"
            );
            let mut lines = vec![format!("start: {}", show_error(sandbox, started))];
            sandbox.session.freeze(hung()).unwrap();
            let exited = sandbox.exit(sleep, Duration::ZERO);
            lines.push(format!("exited when frozen: {exited:?}"));
            lines.extend(sandbox.collect("out").unwrap());
            lines
        },
        &expect![[r#"
            start: `sh` didn't start: Resource temporarily unavailable (os error 11): fix what the error says
            exited when frozen: Some(Signal(9))
            out/kept: kept
            then Ended { reason: "the owner dropped the session" }
            sandboxd: exit status: 0
            left running: 0"#]],
    );
}

fn show_error(sandbox: &Sandbox, outcome: io::Result<()>) -> String {
    sandbox.show(&outcome.unwrap_err())
}

#[test]
fn writes_through_no_link_of_the_role() {
    let mut sandbox = Sandbox::start();
    let link = sandbox.sh("echo leaked", &[]);
    symlink("/proc/self/fd/2", link.stdout.as_str()).unwrap();
    sandbox.session.start(link, hung()).unwrap_err();
    sandbox.end();
}

#[test]
fn ending_the_session() {
    check(
        |sandbox| {
            let launch = sandbox.sh("exec sleep 60", &[]);
            sandbox.session.start(launch, hung()).unwrap();
            let timeout = Duration::from_secs(10);
            let running = processes(&sandbox.root, timeout, |found| !found.is_empty());
            vec![format!("running: {}", running.len())]
        },
        &expect![[r#"
            running: 1
            then Ended { reason: "the owner dropped the session" }
            sandboxd: exit status: 0
            left running: 0"#]],
    );
}

#[test]
fn serves_the_peer_with_its_grant_alone() {
    let dir = TestDir::new();
    let path = tools(dir.path());
    let start = |address: SocketAddrV4, by: i64| {
        let (address, by) = (address.to_string(), unix_seconds(by));
        let args = ["--listen", &address, "--by", &by].map(OsStr::new);
        sandboxd(&path, &args, &[(SANDBOXD_GRANT, OsStr::new(GRANT))])
    };
    let address = unlistened();
    let served = start(address, 3600);
    let presented = |grant: &[u8]| {
        let mut peer = dialed(address.into());
        frame::write(&mut peer, &json!({}), grant).unwrap();
        (read_admission(&mut peer), peer)
    };
    let (refused, _) = presented(&[0xaa; 16]);
    assert!(matches!(refused, Ok(None) | Err(_)));
    let ours: Vec<u8> = (0..16).map(|n| n * 0x11).collect();
    let (admitted, mut peer) = presented(&ours);
    assert_eq!(admitted.unwrap(), Some(Admission::Admitted));
    assert!(read_hello(&mut peer).unwrap().is_some());
    drop(peer);
    assert!(ended(served).starts_with("exit status: 0"));

    let unclaimed = start(unlistened(), -60);
    assert!(ended(unclaimed).starts_with("exit status: 1"));
}

#[test]
fn ends_by_itself_at_the_hard_end() {
    let mut sandboxd = process::command(env!("CARGO_BIN_EXE_sandboxd"), PATH_ONLY);
    sandboxd.args(["serve", "--by-unix-seconds", &unix_seconds(3600)]);
    sandboxd.args(["--until-unix-seconds", &unix_seconds(2)]);
    assert_eq!(exited(&mut sandboxd.spawn().unwrap()).code(), Some(1));
}

#[test]
fn clears_no_place_that_the_role_could_fill() {
    let dir = TestDir::new();
    let held = dir.path().join("weights");
    fs::create_dir(&held).unwrap();
    let own = fs::metadata(&held).unwrap().uid();
    let clear = |uid: u32| {
        let user = format!("{uid}:{uid}");
        let args = ["clear", &user].map(OsStr::new);
        ended(sandboxd(
            OsStr::new(""),
            &[&args[..], &[held.as_os_str()]].concat(),
            &[],
        ))
    };
    assert!(clear(own).contains("write to it"));
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(clear(own + 1).contains("write to it"));
    assert!(held.exists());
}

#[test]
#[ignore = "needs Docker: run cargo xtask live containerd"]
fn serves_in_a_closed_container_alone() {
    let dir = TestDir::new();
    let sandboxd = dir.path().join("sandboxd");
    fs::copy(test_support::sandboxd(), &sandboxd).unwrap();
    fs::set_permissions(&sandboxd, fs::Permissions::from_mode(0o777)).unwrap();
    let mount = format!("--volume={}:{SANDBOXD_PATH}", sandboxd.display());
    let read_only = format!("{mount}:ro");
    let docker = |args: &[&str]| {
        let mut docker = process::command("docker", Environment::Only(&["HOME", "PATH"]));
        let output = docker.args(args).stdin(Stdio::null()).output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        (output.status.success(), said.trim().to_owned())
    };
    let (by, until) = (unix_seconds(60), unix_seconds(3600));
    let said = |options: [&str; 5]| {
        let mut run = vec!["run", "--detach"];
        run.extend(options.iter().filter(|option| !option.is_empty()));
        run.extend([test_support::BUSYBOX_IMAGE, SANDBOXD_PATH, "serve"]);
        run.extend(["--by-unix-seconds", &by, "--until-unix-seconds", &until]);
        let (started, id) = docker(&run);
        assert!(started, "{options:?}");
        let (_, said) = docker(&["exec", "--interactive", &id, SANDBOXD_PATH, "stdio"]);
        docker(&["rm", "--force", &id]);
        said
    };
    let closed = [
        "--network=none",
        "--memory=256m",
        "--user=1234:1235",
        "--tmpfs=/pumpkin:uid=1234",
        &read_only,
    ];
    let served = said(closed);
    assert!(served.contains("{}"), "{served}");
    for (at, open, why) in [
        (0, "", "a network"),
        (1, "--init", "first process"),
        (1, "", "holds no limit"),
        (2, "", "as root"),
        (3, "--volume=/etc:/pumpkin:ro", "holds files"),
        (4, &mount, "could replace"),
    ] {
        let mut options = closed;
        options[at] = open;
        let said = said(options);
        assert!(said.contains(why), "{options:?}: {said}");
    }
}

fn unix_seconds(offset: i64) -> String {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    now.checked_add_signed(offset).unwrap().to_string()
}

fn dialed(address: SocketAddr) -> TcpStream {
    let by = Deadline::after(HUNG);
    let stream = loop {
        match TcpStream::connect(address) {
            Ok(stream) => break stream,
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                assert!(
                    by.remaining().is_some(),
                    "sandboxd never listened: it should listen as it starts"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_read_timeout(Some(HUNG)).unwrap();
    stream.set_write_timeout(Some(HUNG)).unwrap();
    stream
}

#[test]
fn reading_while_collecting() {
    check(
        |sandbox| {
            let tree = pattern(4 * MAX_BODY_BYTES);
            fs::write(sandbox.root.join("out/tree"), &tree).unwrap();
            let (mut gateway, sandboxd) = fake_gateway(sandbox, "fake.sock");
            let frames = collect_and_put(&sandbox.root, &tree);
            let sent = (frames.iter())
                .try_for_each(|(message, body)| frame::write(&mut gateway, message, body));
            let mut lines = match sent {
                Ok(()) => {
                    let mut lines = vec!["the put, while the collect is held: sent".to_owned()];
                    lines.extend(hear_both(&mut gateway, &tree));
                    let put = fs::read(sandbox.root.join("in/put")).unwrap();
                    lines.push(format!("the put's file: intact: {}", put == tree));
                    lines
                }
                Err(error) => vec![format!("the put, while the collect is held: {error}")],
            };
            drop(gateway);
            lines.push(format!("the fake gateway's sandboxd: {}", ended(sandboxd)));
            lines
        },
        &expect![[r#"
            the put, while the collect is held: sent
            the collect: file RelativePath("tree") of 4194304 bytes, intact: true
            the put: done
            the put's file: intact: true
            the fake gateway's sandboxd: exit status: 0
            then Ended { reason: "the owner dropped the session" }
            sandboxd: exit status: 0
            left running: 0"#]],
    );
}

// Without its mode, which the umask decides.
fn entry_shown(entry: &Entry) -> String {
    match entry {
        Entry::Dir { path, mode: _ } => format!("dir {path:?}"),
        Entry::File {
            path,
            size,
            mode: _,
        } => format!("file {path:?} of {size} bytes"),
    }
}

fn collect_and_put<'a>(root: &Path, bytes: &'a [u8]) -> Vec<(ToSandbox, &'a [u8])> {
    let collect = ToSandbox::Collect {
        stream: 1,
        path: absolute(&root.join("out")),
    };
    let put = ToSandbox::Put {
        stream: 2,
        dir: absolute(&root.join("in")),
        root: Root::Kept,
    };
    let entry = Entry::File {
        path: relative("put"),
        size: bytes.len() as u64,
        mode: file_mode(),
    };
    let mut frames = vec![
        (collect, &[][..]),
        (put, &[]),
        (ToSandbox::Entry { stream: 2, entry }, &[]),
    ];
    let data = bytes.chunks(MAX_BODY_BYTES);
    frames.extend(data.map(|chunk| (ToSandbox::Data { stream: 2 }, chunk)));
    frames.push((ToSandbox::End { stream: 2 }, &[]));
    frames
}

fn hear_both(gateway: &mut UnixStream, tree: &[u8]) -> Vec<String> {
    let (mut entries, mut collected) = (Vec::new(), Vec::new());
    let (mut collect, mut put) = (None, None);
    while collect.is_none() || put.is_none() {
        let (message, body) = match frame::read::<FromSandbox>(gateway) {
            Ok(Some(frame)) => frame,
            Ok(None) => return vec!["sandboxd ended the session".to_owned()],
            Err(error) => return vec![format!("reading the session failed: {error}")],
        };
        match message {
            FromSandbox::Entry { stream: 1, entry } => entries.push(entry_shown(&entry)),
            FromSandbox::Data { stream: 1 } => collected.extend_from_slice(&body),
            FromSandbox::End { stream: 1 } => {
                let intact = collected == tree;
                let entries = entries.join(", ");
                collect = Some(format!("the collect: {entries}, intact: {intact}"));
            }
            FromSandbox::Done { stream: 2 } => put = Some("the put: done".to_owned()),
            other => return vec![format!("sandboxd sent {other:?} out of turn")],
        }
    }
    [collect, put].into_iter().flatten().collect()
}

fn fake_gateway(sandbox: &Sandbox, name: &str) -> (UnixStream, Child) {
    let socket = sandbox.socket(name);
    let gateway = UnixListener::bind(&socket).unwrap();
    gateway.set_nonblocking(true).unwrap();
    let sandboxd = sandbox.sandboxd(&[socket.as_ref()], &[]);
    // A `sandboxd` that never connects fails the test rather than hang it.
    let by = Deadline::after(HUNG);
    let mut connection = loop {
        match gateway.accept() {
            Ok((connection, _)) => break connection,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    by.remaining().is_some(),
                    "sandboxd never connected: it should connect as it starts"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    connection.set_nonblocking(false).unwrap();
    connection.set_read_timeout(Some(HUNG)).unwrap();
    connection.set_write_timeout(Some(HUNG)).unwrap();
    read_hello(&mut connection).unwrap().unwrap();
    (connection, sandboxd)
}

fn sandboxd(path: &OsStr, args: &[&OsStr], env: &[(&str, &OsStr)]) -> Child {
    let mut sandboxd = process::command(env!("CARGO_BIN_EXE_sandboxd"), PATH_ONLY);
    sandboxd
        .args(args)
        .env("PATH", path)
        .envs(env.iter().copied());
    sandboxd.stderr(Stdio::piped()).spawn().unwrap()
}

fn ended(mut sandboxd: Child) -> String {
    let status = exited(&mut sandboxd);
    let mut stderr = String::new();
    let mut pipe = sandboxd.stderr.take().unwrap();
    pipe.read_to_string(&mut stderr).unwrap();
    match stderr.trim_end() {
        "" => status.to_string(),
        why => format!("{status}: {why}"),
    }
}
