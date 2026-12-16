#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]
#![expect(
    clippy::print_stderr,
    reason = "a failed test shows its containers' logs"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

mod assets;

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use std::{fs, thread};

use carrier::socket::{SocketListener, Sockets};
use containerd::Client;
use containerd_provider::{AssetCache, Containerd};
use engine::{
    BuildContext, BuildKit, BuildKitConfig, BuildKitHost, Platform as ImagePlatform, Recipe,
    Started as BuildStarted, finish,
};
use expect_test::{Expect, expect};
use gateway::Complete;
use gateway::channel::Notice;
use provider::{Create, Provider, Reservation, Role, RunTag, SandboxId, Sweep};
use recipe::Given;
use schema::frame::{self, MAX_MESSAGE_BYTES};
use schema::ir::{AbsolutePath, Argv, Container, Env, EnvVar, Image, Mode, Name, Resources};
use schema::sandbox::op::{
    CallReply, CommandEnd, CommandStatus, Failure, FailureCode, JobReply, JobState, Last,
    LeaseRemaining, LeaseReply, LeaseState, LeaseStatusReply, OpCall, OpReply, OpsReply,
    OutputReply, Receipt, Remaining, Returned, SessionOp, StatusReply,
};
use schema::sandbox::tree::Limits;
use schema::sandbox::{
    ExitStatus, Launch, MAX_MODEL_REQUEST_BYTES, MAX_MODEL_REQUESTS_IN_FLIGHT,
    MAX_OP_PAYLOAD_BYTES, MODEL_PORT, OpPayloadLimit, RelativePath, Root, SOCKET_NAME, SocketDial,
    ToSandbox, dir_mode, file_mode,
};
use stdx::Context;
use stdx::time::{Clock as _, Machine};
use test_support::sandbox::{self, Client as SandboxClient, Put};
use test_support::suite::{
    LocalCreates, Locals, Subject, asked, from_now, reserve_with_room, suite_role,
};
use test_support::{BUSYBOX, CTL, TestDir, ctr, hung};

// The roles that a fixture reserves for, one to a phase, so that a test may start any of them.
const ROLES: [&str; 8] = [
    "confined", "first", "leaver", "model", "ops", "refused", "stand-in", "turns",
];

struct Fixture {
    sandboxd: PathBuf,
    dir: PathBuf,
    sockets: Sockets,
    local: LocalCreates,
    run: RunTag,
    other_run: RunTag,
    // Held for the fixture's life: a create takes its share of the run's reservation.
    _held: Reservation,
}

impl Fixture {
    fn new(name: &str, dir: &Path) -> Self {
        let tag = |suffix: &str| format!("pk-{}-{name}{suffix}", std::process::id());
        let tag = |suffix: &str| RunTag::try_from(tag(suffix)).unwrap();
        let run = tag("");
        let phases: Vec<Vec<Role>> = ROLES.iter().map(|&name| vec![suite_role(name)]).collect();
        let held = reserve_with_room(provider(), &run, &phases);
        Self {
            sandboxd: test_support::sandboxd(),
            sockets: Sockets::create(dir.join("sockets")).unwrap(),
            local: LocalCreates::default(),
            dir: dir.to_owned(),
            run,
            other_run: tag("-other"),
            _held: held,
        }
    }

    fn start(&self, run: &RunTag, role: &str) -> Started {
        self.try_start(run, role, &self.sandboxd, &image(), None, false)
            .unwrap()
    }

    fn try_start(
        &self,
        run: &RunTag,
        role: &str,
        sandboxd: &Path,
        image: &Image,
        ops: Option<OpPayloadLimit>,
        model: bool,
    ) -> Result<Started, String> {
        let (create, dial, meeting) =
            self.publish(run, role, sandboxd, image, ops.is_some(), model)?;
        self.start_created(&create, dial, meeting, ops, model)
    }

    fn start_created(
        &self,
        create: &Create,
        dial: SocketDial,
        meeting: SocketListener,
        ops: Option<OpPayloadLimit>,
        model: bool,
    ) -> Result<Started, String> {
        let run = &create.run;
        let by = startup();
        let id = self.local.create(provider(), create, dial)?;
        let set_up = sandbox::open(meeting, by, ops, model)
            .map_err(|error| error.to_string())
            .and_then(|mut session| {
                session
                    .set_up(by)
                    .context(format_args!("sandbox {}", id.as_str()))?;
                Ok(session)
            });
        match set_up {
            Ok(session) => Ok(Started { id, session }),
            Err(error) => {
                let console = self.local.console(provider(), run, &id).unwrap();
                provider().delete(run, &[id]).unwrap();
                Err(format!(
                    "{error}; its console ends: {}",
                    console.text.trim()
                ))
            }
        }
    }

    fn publish(
        &self,
        run: &RunTag,
        role: &str,
        sandboxd: &Path,
        image: &Image,
        ops: bool,
        model: bool,
    ) -> Result<(Create, SocketDial, SocketListener), String> {
        let name = Name::try_from(role.to_owned()).unwrap();
        let (dial, meeting) = self.sockets.listen(&name).unwrap();
        let image = provider()
            .publish_image(image, &|| false)
            .map_err(|error| error.to_string())?;
        let sandboxd = provider()
            .publish_sandboxd(sandboxd, &|| false)
            .map_err(|error| error.to_string())?;
        // The provider's one class.
        let class = provider().ready().classes.keys().next().unwrap().clone();
        let by = from_now(declared_startup());
        let create = Create {
            ops,
            model,
            ..asked(run, role, class, (&image, &sandboxd), by)
        };
        Ok((create, dial, meeting))
    }
}

struct Started {
    id: SandboxId,
    session: SandboxClient,
}

impl Started {
    fn id(&self) -> &str {
        self.id.as_str()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Nothing here panics, since a panic while a failed test unwinds would abort the test
        // binary and hide the other tests' results: failures are printed instead. Without an
        // engine, no test started a container.
        if let Ok(provider) = connected() {
            let provider: &dyn provider::Sweep = provider;
            for run in [&self.run, &self.other_run] {
                if thread::panicking()
                    && let Err(error) = show_logs(&self.local, run)
                {
                    eprintln!("the logs of run {} can't be shown: {error}", run.as_str());
                }
                let listed = self
                    .local
                    .confirm(provider, run)
                    .and_then(|()| provider.list(run));
                let deleted = listed.and_then(|listed| {
                    let deleted = provider.delete(run, &listed);
                    deleted.map_err(|error| error.to_string())
                });
                if let Err(error) = deleted {
                    eprintln!("run {} can't be cleaned up: {error}", run.as_str());
                }
            }
        }
    }
}

fn reached() -> &'static Result<Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let client = Client::connect(
            &test_support::containerd_socket(),
            &test_support::containerd_namespace(),
        )?;
        Ok(client)
    })
}

fn buildkit() -> &'static BuildKit {
    static BK: OnceLock<BuildKit> = OnceLock::new();
    BK.get_or_init(|| {
        let host = BuildKitHost::try_from(test_support::buildkit_host()).unwrap();
        BuildKit::connect(BuildKitConfig { host }, &buildkit_dir()).unwrap()
    })
}

fn simulated_create(tag: &str, role: &str) -> Create {
    use provider::{ImageRef, SandboxdRef};

    let run = RunTag::try_from(tag.to_owned()).unwrap();
    let image = ImageRef::from("image".to_owned());
    let sandboxd = SandboxdRef::from("/sandboxd".to_owned());
    asked(
        &run,
        role,
        containerd_provider::HOST.class,
        (&image, &sandboxd),
        from_now(test_support::HUNG),
    )
}

#[test]
fn simulated_runs_reserve_disjoint_whole_cores_until_release() {
    use std::num::NonZeroUsize;

    use containerd::simulation::Daemon;
    use containerd_provider::Simulated;
    use provider::Simulated as _;
    use schema::ir::MILLIS_PER_CPU;

    let host = Simulated::new(Daemon::new(NonZeroUsize::MAX));
    let first = simulated_create("first", "agent");
    let mut second = simulated_create("second", "agent");
    let total = Simulated::class().offers.cpu_millis.get();
    second.role.resources.cpu_millis = NonZeroU64::new(total - MILLIS_PER_CPU).unwrap();

    // The half-CPU agent and the judge in the next phase share one whole core.
    let phases = [vec![first.role.clone()], vec![suite_role("judge")]];
    let first_hold = host.reserve(&first.run, &phases).unwrap();
    assert!(host.reserve(&first.run, &phases).is_err());
    let _second_hold = host
        .reserve(&second.run, &[vec![second.role.clone()]])
        .unwrap();
    let third = simulated_create("third", "agent");
    assert!(host.reserve(&third.run, &phases).is_err());

    let local = LocalCreates::default();
    let launch = |create: &Create| {
        local.create(
            &host,
            create,
            SocketDial {
                dir: "/gateway".into(),
            },
        )
    };
    let assigned = |id: &SandboxId| {
        let inventory = host.daemon.inventory();
        let spec = inventory.containers[id.as_str()].spec.as_ref().unwrap();
        let oci: serde_json::Value = serde_json::from_slice(&spec.value).unwrap();
        cpu_list(oci["linux"]["resources"]["cpu"]["cpus"].as_str().unwrap())
    };
    let first_id = launch(&first).unwrap();
    let second_id = launch(&second).unwrap();
    let one = assigned(&first_id);
    let rest = assigned(&second_id);
    assert_eq!(one.len(), 1);
    assert_eq!(rest.len() as u64, total / MILLIS_PER_CPU - 1);
    assert!(one.is_disjoint(&rest));

    host.delete(&first.run, &[first_id]).unwrap();
    assert!(host.reserve(&third.run, &phases).is_err());
    drop(first_hold);
    assert!(launch(&first).is_err());
    let _third_hold = host.reserve(&third.run, &phases).unwrap();
    assert_eq!(assigned(&launch(&third).unwrap()), one);
    assert!(host.daemon.running(second_id.as_str()));
}

#[test]
fn the_console_reads_a_bounded_tail_from_the_owned_log() {
    use std::num::NonZeroUsize;

    use containerd::simulation::Daemon;
    use containerd_provider::Simulated;
    use provider::Simulated as _;
    use provider::operation::{Completion, Peer, Prepare as _, Request};

    struct DiskLog<'a> {
        host: &'a Simulated,
        file: PathBuf,
    }

    impl Peer for DiskLog<'_> {
        fn execute(&self, request: Request) -> Completion {
            if let Request::Tail { path, bytes } = request {
                assert_eq!(path, Path::new("/logs/ours.agent.log"));
                assert_eq!(bytes, 64 << 10);
                return Request::Tail {
                    path: self.file.clone(),
                    bytes,
                }
                .execute();
            }
            self.host.execute(request)
        }
    }

    let dir = TestDir::new();
    let host = Simulated::new(Daemon::new(NonZeroUsize::MAX));
    let request = simulated_create("ours", "agent");
    let run = &request.run;
    let _held = host.reserve(run, &[vec![request.role.clone()]]).unwrap();
    let id = LocalCreates::default()
        .create(
            &host,
            &request,
            SocketDial {
                dir: "/gateway".into(),
            },
        )
        .unwrap();
    let log = DiskLog {
        host: &host,
        file: dir.path().join("log"),
    };
    let plan = host.prepare(run, &request.role, &request.image).unwrap();
    let console = || {
        let mut pending = plan.console(run, &id, Machine.now()).unwrap();
        pending.peer = Some(&log);
        test_support::suite::finish(pending, |_| panic!("unexpected console checkpoint"))
            .unwrap()
            .text
    };

    assert_eq!(console(), "");
    fs::write(&log.file, format!("discarded{}end", "x".repeat(64 << 10))).unwrap();
    let tail = console();
    assert_eq!(tail.len(), (64 << 10) + 1);
    assert!(tail.ends_with("end\n"));
    fs::write(&log.file, format!("old\n{}end", "line\n".repeat(19))).unwrap();
    assert_eq!(console(), format!("{}end\n", "line\n".repeat(19)));
    host.delete(run, &[id]).unwrap();
}

#[test]
fn a_late_container_and_a_lost_lease_delete_reply_can_be_swept() {
    use std::num::NonZeroUsize;

    use containerd::simulation::{Daemon, Fault, Rpc};
    use containerd_provider::Simulated;
    use provider::Simulated as _;

    let create = simulated_create("ours", "box");
    let run = &create.run;
    for (fault, lost, action) in [
        (
            Fault::After(Rpc::DeleteLease),
            Rpc::DeleteLease,
            "releasing lease `ours.box`",
        ),
        (
            Fault::DelayedContainer,
            Rpc::CreateContainer,
            "creating container `ours.box`",
        ),
    ] {
        let provider = Simulated::new(Daemon::new(NonZeroUsize::MIN));
        let _reservation = provider.reserve(run, &[vec![create.role.clone()]]).unwrap();
        let local = LocalCreates::default();
        let dial = SocketDial {
            dir: "/gateway".into(),
        };
        provider.daemon.arm(fault, 0);
        let why = local.create(&provider, &create, dial).unwrap_err();
        assert!(why.contains(action), "{why}");
        assert_eq!(provider.daemon.inventory().lost_replies, [lost]);
        assert!(
            !provider
                .daemon
                .inventory()
                .reached
                .contains_key(&Rpc::GetContainer)
        );
        if fault == Fault::DelayedContainer {
            assert!(local.confirm(&provider, run).is_err());
            assert_eq!(provider.daemon.inventory().published_late, ["ours.box"]);
        }
        local.confirm(&provider, run).unwrap();
        let listed = provider.list(run).unwrap();
        assert_eq!(listed, [SandboxId::from("ours.box".to_owned())]);
        provider.delete(run, &listed).unwrap();
        assert_eq!(provider.list(run).unwrap(), []);
    }
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn interrupted_image_publish() {
    let dir = TestDir::new();
    let client = Client::connect(
        &test_support::containerd_socket(),
        &test_support::containerd_namespace(),
    )
    .unwrap();
    let provider = Containerd::connect(
        client,
        AssetCache::new(&dir.path().join("assets")),
        dir.path().join("logs"),
        None,
    )
    .unwrap();
    let image = Image::try_from(format!("sha256:{}", "0".repeat(64))).unwrap();
    let result = provider.publish_image(&image, &|| true);
    assert!(matches!(result, Err(provider::PublishError::Interrupted)));
}

fn connected() -> &'static Result<Containerd, String> {
    static PROVIDER: OnceLock<Result<Containerd, String>> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        let client = reached().as_ref().map_err(String::clone)?.clone();
        Containerd::connect(client, cache(), logs_dir(), None)
    })
}

fn cache() -> AssetCache {
    AssetCache::new(&Path::new(env!("CARGO_TARGET_TMPDIR")).join("assets"))
}

fn buildkit_dir() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("buildkit")
}

fn logs_dir() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("containerd-logs")
}

fn client() -> &'static Client {
    reached().as_ref().unwrap()
}

fn provider() -> &'static Containerd {
    connected().as_ref().unwrap()
}

fn startup() -> Duration {
    Machine.now() + declared_startup()
}

fn declared_startup() -> Duration {
    let class = provider().ready().classes.values().next().unwrap();
    Duration::from_secs(class.startup_seconds.get())
}

fn container_ids(run: &RunTag) -> Result<Vec<String>, String> {
    let filter = format!("labels.\"pumpkin.run\"=={}", run.as_str());
    let mut ids: Vec<String> = client()
        .list_containers(&filter)?
        .into_iter()
        .map(|summary| summary.id)
        .collect();
    ids.sort();
    Ok(ids)
}

fn show_logs(local: &LocalCreates, run: &RunTag) -> Result<(), String> {
    for id in container_ids(run)? {
        let console = local.console(provider(), run, &SandboxId::from(id.clone()))?;
        eprintln!("logs of {id}:\n{}", console.text);
    }
    Ok(())
}

fn image() -> Image {
    static ID: OnceLock<Image> = OnceLock::new();
    let id = ID.get_or_init(|| {
        let recipe = format!("FROM {BUSYBOX}\nRUN mkdir --mode=1777 /workspace\n");
        let context = BuildContext::default();
        let given = Given::default();
        let started = buildkit()
            .start_to_containerd(
                &context,
                &Recipe::Text(recipe),
                &given,
                "pumpkin-containerd-tests",
                client().clone(),
                &ImagePlatform::sandboxd(),
            )
            .unwrap();
        let built = match started {
            BuildStarted::Found(built) => built,
            BuildStarted::Building(building) => finish(&mut vec![((), building)]).1.unwrap(),
        };
        built.image().clone()
    });
    id.clone()
}

fn unpulled() -> Image {
    Image::try_from(format!("sha256:{}", "0".repeat(64))).unwrap()
}

fn check(name: &str, scenario: impl FnOnce(&Fixture) -> Vec<String>, expect: &Expect) {
    let dir = TestDir::new();
    let fixture = Fixture::new(name, dir.path());
    expect.assert_eq(&scenario(&fixture).join("\n"));
}

fn absolute(path: &str) -> AbsolutePath {
    AbsolutePath::try_from(path.to_owned()).unwrap()
}

fn relative(path: &str) -> RelativePath {
    RelativePath::try_from(path.to_owned()).unwrap()
}

fn launch(n: u32, script: &str) -> Launch {
    Launch {
        argv: Argv::try_from(["sh", "-c", script].map(str::to_owned).to_vec()).unwrap(),
        env: Env::try_from(vec![
            EnvVar::try_from("HOME=/pumpkin/home".to_owned()).unwrap(),
        ])
        .unwrap(),
        cwd: absolute("/pumpkin/home"),
        stdin: None,
        stdout: absolute(&format!("/pumpkin/log/{n}.stdout")),
        stderr: absolute(&format!("/pumpkin/log/{n}.stderr")),
    }
}

fn by() -> Duration {
    Machine.now() + Duration::from_secs(30)
}

fn sh(sandbox: &mut Started, n: u32, script: &str) -> ExitStatus {
    sandbox.session.start(launch(n, script), hung()).unwrap();
    match sandbox.session.next(by()).unwrap() {
        Notice::Exited(status) => status,
        other => panic!("expected the command's exit, got {other:?}"),
    }
}

fn serve(sandbox: &mut Started, payload: &[u8]) -> (ExitStatus, Vec<String>) {
    let deadline = by();
    let mut asked = Vec::new();
    loop {
        match sandbox.session.next(deadline).unwrap() {
            Notice::Exited(status) => return (status, asked),
            Notice::Op(op) => asked.push(reply(&mut sandbox.session, op, payload)),
            model @ Notice::Model { .. } => asked.push(respond(&mut sandbox.session, model)),
            other => panic!("unexpected sandbox message {other:?} after {asked:?}"),
        }
    }
}

fn collect(fixture: &Fixture, sandbox: &mut Started, dir: &str) -> Vec<String> {
    let into = fixture.dir.join(format!("collected-{dir}"));
    let limits = Limits {
        bytes: 1 << 20,
        entries: 100,
    };
    let from = absolute(&format!("/pumpkin/{dir}"));
    sandbox
        .session
        .collect(&from, &into, limits, hung())
        .unwrap();
    let mut lines = Vec::new();
    list(&into, &into, &mut lines);
    lines
}

fn list(base: &Path, dir: &Path, lines: &mut Vec<String>) {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            list(base, &path, lines);
        } else {
            let name = path.strip_prefix(base).unwrap().display();
            let contents = fs::read_to_string(&path).unwrap();
            lines.push(format!(
                "{name}: {}",
                contents.trim_end().replace('\n', "; ")
            ));
        }
    }
}

fn processes(sandbox: &Started, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ps = ctr().args(["tasks", "ps", sandbox.id()]).output().unwrap();
        let ps = String::from_utf8(ps.stdout).unwrap();
        let commands = ps.lines().skip(1).filter_map(|line| {
            let pid = line.split_whitespace().next()?;
            let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let cmd = bytes
                .split(|&b| b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            (!cmd.is_empty()).then_some(cmd)
        });
        let listed = commands.collect::<Vec<_>>().join(", ");
        if done(&listed) || Instant::now() >= deadline {
            return listed;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// A role's command exits leaving processes that freezing kills: one orphaned to `sandboxd`, and
// one in a session of its own, outside its command's process group.
#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn freezes_what_it_left() {
    check(
        "freezes",
        |fixture| {
            let mut sandbox = fixture.start(&fixture.run, "leaver");
            let (dir, payload) = (relative("in/payload"), relative("in/payload/raw"));
            let put = [
                Put::Dir(dir, dir_mode()),
                Put::File(payload, file_mode(), b"ledger"),
            ];
            sandbox
                .session
                .put(&absolute("/pumpkin"), Root::Kept, put, hung())
                .unwrap();
            let script = r#"
                printf '{"bytes": %s}' "$(wc -c < ../in/payload/raw)" > ../out/result.json
                mkdir ../out/evidence && echo kept > ../out/evidence/evidence.txt
                echo "user $(id -u):$(id -g) home=$HOME in $(pwd)"
                (sleep 600 &); setsid sleep 600 &
                exit 3"#;
            let mut lines = vec![format!("{:?}", sh(&mut sandbox, 1, script))];
            // The script exits without waiting for its sleeps, which may not run yet: until then,
            // each shows as the command that starts it, beside the subshell that forks one.
            let left = "/.pumpkin/sandboxd /.pumpkin/gateway/s --epoll, sleep 600, sleep 600";
            let before = processes(&sandbox, |listed| listed == left);
            lines.push(format!("before freezing: {before}"));
            // Freezing returns once the processes it kills are gone.
            sandbox.session.freeze(hung()).unwrap();
            let after = processes(&sandbox, |_| true);
            lines.push(format!("after freezing: {after}"));
            lines.extend(collect(fixture, &mut sandbox, "out"));
            lines.extend(collect(fixture, &mut sandbox, "log"));
            lines
        },
        &expect![[r#"
            Code(3)
            before freezing: /.pumpkin/sandboxd /.pumpkin/gateway/s --epoll, sleep 600, sleep 600
            after freezing: /.pumpkin/sandboxd /.pumpkin/gateway/s --epoll
            evidence/evidence.txt: kept
            result.json: {"bytes": 6}
            1.stderr: 
            1.stdout: user 4242:4243 home=/pumpkin/home in /pumpkin/home"#]],
    );
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn confinement() {
    check(
        "confinement",
        |fixture| {
            let mut sandbox = fixture.start(&fixture.run, "confined");
            let script = r#"
                echo "interfaces: $(ls /sys/class/net)"
                nc -w 2 1.1.1.1 80 </dev/null >/dev/null 2>&1
                echo "outbound connect: exit $?"
                echo "TCP listeners: $(awk '$4 == "0A"' /proc/net/tcp /proc/net/tcp6 | wc -l)"
                grep -E '^(Cap|NoNewPrivs|Seccomp:)' /proc/self/status
                echo "uid=$(id -u) gid=$(id -g)"
                echo "/.pumpkin holds:" $(ls /.pumpkin)
                echo "/pumpkin holds:" $(ls -A /pumpkin)
                ln -s /.pumpkin/sandboxd sandboxctl && echo "sandboxctl ops: $(./sandboxctl ops 2>&1)"
                for limit in cpu.max memory.max memory.swap.max pids.max; do
                    echo "$limit: $(cat /sys/fs/cgroup/$limit)"
                done
                echo "core file size: $(ulimit -c)"
                awk '$2 ~ /^\/(pumpkin|tmp|dev\/shm|dev\/mqueue)$/ { print $3 " at " $2 }' /proc/mounts | sort
                echo "/pumpkin: $(stat -c '%u:%g %a' /pumpkin), $(df -k /pumpkin | awk 'NR == 2 { print $2 }') KiB"
                printf '#!/bin/sh\necho ran\n' > /pumpkin/home/program && chmod +x /pumpkin/home/program
                echo "a program in /pumpkin: $(/pumpkin/home/program 2>&1)"
                for file in /tmp/x /.pumpkin/sandboxd /.pumpkin/gateway/x /etc/hosts /workspace/x \
                    /pumpkin/home/x /dev/shm/x /proc/1/fd/1; do
                    if echo > $file 2>/dev/null; then echo "$file: writable"; else echo "$file: refused"; fi
                done
                touch /dev/mqueue/x && echo "/dev/mqueue/x: made""#;
            let status = sh(&mut sandbox, 1, script);
            let mut lines = vec![format!("{status:?}")];
            lines.extend(collect(fixture, &mut sandbox, "log"));
            let console = fixture
                .local
                .console(provider(), &fixture.run, &sandbox.id)
                .unwrap();
            lines.push(format!("log: {:?}", console.text));
            lines
        },
        &expect![[r#"
            Code(0)
            1.stderr: sh: can't create /tmp/x: Read-only file system; sh: can't create /.pumpkin/sandboxd: Read-only file system; sh: can't create /.pumpkin/gateway/x: Read-only file system; sh: can't create /etc/hosts: Permission denied; sh: can't create /proc/1/fd/1: Permission denied
            1.stdout: interfaces: lo; outbound connect: exit 1; TCP listeners: 0; CapInh:	0000000000000000; CapPrm:	0000000000000000; CapEff:	0000000000000000; CapBnd:	0000000000000000; CapAmb:	0000000000000000; NoNewPrivs:	1; Seccomp:	2; uid=4242 gid=4243; /.pumpkin holds: gateway sandboxd; /pumpkin holds: home in log out; sandboxctl ops: sandboxctl: sandboxd at /pumpkin/sandboxctl/socket can't be reached: No such file or directory (os error 2): run sandboxctl in a sandbox that serves ops; cpu.max: 50000 100000; memory.max: 268435456; memory.swap.max: 0; pids.max: 4096; core file size: 0; mqueue at /dev/mqueue; tmpfs at /dev/shm; tmpfs at /pumpkin; tmpfs at /tmp; /pumpkin: 4242:4243 755, 1048576 KiB; a program in /pumpkin: ran; /tmp/x: refused; /.pumpkin/sandboxd: refused; /.pumpkin/gateway/x: refused; /etc/hosts: refused; /workspace/x: writable; /pumpkin/home/x: writable; /dev/shm/x: writable; /proc/1/fd/1: refused; /dev/mqueue/x: made
            log: """#]],
    );
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is what each share shows, and the snapshot"
)]
fn cpus() {
    check(
        "cpus",
        |fixture| {
            let sized = |name: &str, cpus: u64| Role {
                resources: schema::workflow::Resources {
                    cpu_millis: NonZeroU64::new(cpus * 1000).unwrap(),
                    ..suite_role(name).resources
                },
                ..suite_role(name)
            };
            let first = &fixture.other_run;
            let runners = || Role {
                instances: NonZeroU32::new(2).unwrap(),
                ..sized("runner", 1)
            };
            let phases = [
                vec![sized("agent", 2), sized("train", 1), runners()],
                vec![sized("final", 2)],
            ];
            let reserved = reserve_with_room(provider(), first, &phases);
            let start = |run: &RunTag, name: &str, role: Role, instance: u32| {
                let made = fixture.publish(run, name, &fixture.sandboxd, &image(), false, false);
                let (mut create, dial, meeting) = made.unwrap();
                (create.role, create.instance) = (role, instance);
                fixture
                    .start_created(&create, dial, meeting, None, false)
                    .unwrap()
            };
            let mut started = [
                ("the agent", start(first, "agent", sized("agent", 2), 0)),
                ("the trainer", start(first, "train", sized("train", 1), 0)),
                ("a runner", start(first, "runner-0", runners(), 0)),
                ("another runner", start(first, "runner-1", runners(), 1)),
                (
                    "another run's role",
                    start(&fixture.run, "leaver", suite_role("leaver"), 0),
                ),
            ];
            let mut lines = Vec::new();
            let mut sets = Vec::new();
            for (name, sandbox) in &mut started {
                let (given, seen) = given_and_seen(fixture, sandbox);
                let whole = given.iter().all(|&cpu| siblings(cpu).is_subset(&given));
                lines.push(format!(
                    "{name}: on whole cores: {whole}, as it sees them: {}",
                    seen == given
                ));
                sets.push(given);
            }
            let apart =
                (0..sets.len()).all(|a| (a + 1..sets.len()).all(|b| sets[a].is_disjoint(&sets[b])));
            lines.push(format!("each apart from the others: {apart}"));
            let online = fs::read_to_string("/sys/devices/system/cpu/online").unwrap();
            let online = cpu_list(&online);
            let count = online.len() as u64;
            let cores = online
                .into_iter()
                .map(siblings)
                .collect::<BTreeSet<_>>()
                .len();
            let threads = count / cores as u64;
            let held = sets.iter().flatten().map(|&cpu| siblings(cpu));
            let held = held.collect::<BTreeSet<_>>().len() as u64;
            let wide = RunTag::try_from(format!("{}-wide", fixture.run.as_str())).unwrap();
            // One core more than the others leave.
            let left = threads * (cores as u64 - held + 1);
            let left = provider().reserve(&wide, &[vec![sized("wide", left)]]);
            let refused = left.unwrap_err();
            let named = [first, &fixture.run]
                .iter()
                .all(|run| refused.contains(run.as_str()));
            lines.push(format!(
                "one that needs more than are left: refused, naming them: {named}"
            ));
            let more = provider().reserve(&wide, &[vec![sized("wide", count + 1)]]);
            let more = more.unwrap_err();
            let more = more.replace(&(count + 1).to_string(), "<cpus + 1>");
            let more = more.replace(&format!("{count} CPUs"), "<cpus> CPUs");
            let more = more.replace(&cores.to_string(), "<cores>");
            lines.push(format!("one that needs more than the machine has: {more}"));
            drop(reserved);
            lines
        },
        &expect![[r#"
            the agent: on whole cores: true, as it sees them: true
            the trainer: on whole cores: true, as it sees them: true
            a runner: on whole cores: true, as it sees them: true
            another runner: on whole cores: true, as it sees them: true
            another run's role: on whole cores: true, as it sees them: true
            each apart from the others: true
            one that needs more than are left: refused, naming them: true
            one that needs more than the machine has: the roles that run at once need more whole cores than the <cores> that sandboxes get, <cpus> CPUs in all, as each sandbox holds whole cores for its CPUs (`wide` <cpus + 1>): change their needs, or run it where sandboxes are larger"#]],
    );
}

fn given_and_seen(fixture: &Fixture, sandbox: &mut Started) -> (BTreeSet<u32>, BTreeSet<u32>) {
    sh(
        sandbox,
        1,
        "cat /sys/fs/cgroup/cpuset.cpus.effective; grep Cpus_allowed_list /proc/self/status | cut -f 2",
    );
    let seen = collect(fixture, sandbox, "log");
    fs::remove_dir_all(fixture.dir.join("collected-log")).unwrap();
    let stdout = seen
        .iter()
        .find_map(|line| line.strip_prefix("1.stdout: "))
        .unwrap_or_default();
    let (given, allowed) = stdout.split_once("; ").unwrap();
    (cpu_list(given), cpu_list(allowed))
}

fn siblings(cpu: u32) -> BTreeSet<u32> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    cpu_list(&fs::read_to_string(path).unwrap())
}

fn cpu_list(text: &str) -> BTreeSet<u32> {
    let ranges = text.trim().split(',').filter(|range| !range.is_empty());
    ranges
        .flat_map(|range| {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            first.parse::<u32>().unwrap()..=last.parse().unwrap()
        })
        .collect()
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn suite() {
    test_support::suite::check(&[("containerd", &Platform)]);
}

struct Platform;

impl Subject for Platform {
    fn connect(&self) -> Result<Box<dyn test_support::suite::Connected + '_>, String> {
        Ok(Box::new(Containerd::connect(
            client().clone(),
            cache(),
            logs_dir(),
            None,
        )?))
    }

    fn locals(&self, dir: &Path) -> Locals {
        // One that no user may execute, which the container's start fails to run.
        let broken = dir.join("unexecutable");
        fs::write(&broken, "not a program").unwrap();
        Locals {
            image: image(),
            sandboxd: test_support::sandboxd(),
            mute: mute_sandboxd(dir),
            broken,
            unreachable_image: unpulled(),
            unreachable_sandboxd: dir.join("absent"),
        }
    }

    // Pausing freezes every process in the container, `sandboxd` among them, before it returns.
    fn stall(&self, id: &SandboxId) {
        let output = ctr()
            .args(["tasks", "pause", id.as_str()])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn held(&self, run: &RunTag) -> Vec<SandboxId> {
        let held = container_ids(run).unwrap();
        held.into_iter().map(SandboxId::from).collect()
    }

    fn reserves(&self) -> bool {
        true
    }
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn console() {
    check(
        "console",
        |fixture| {
            let stand_in = mute_sandboxd(&fixture.dir);
            let published =
                fixture.publish(&fixture.run, "stand-in", &stand_in, &image(), false, false);
            let (create, dial, _) = published.unwrap();
            let id = fixture.local.create(provider(), &create, dial).unwrap();
            client()
                .wait_task(id.as_str(), Duration::from_secs(30))
                .unwrap();
            let console = fixture
                .local
                .console(provider(), &fixture.run, &id)
                .unwrap();
            vec![format!("console: {}", console.text.trim())]
        },
        &expect![[r#"
            console: sandboxd: a stand-in, which exits without dialing"#]],
    );
}

fn mute_sandboxd(dir: &Path) -> PathBuf {
    let mute = dir.join("stand-in-sandboxd");
    let script = "#!/bin/sh\necho 'sandboxd: a stand-in, which exits without dialing' >&2\n";
    fs::write(&mute, script).unwrap();
    fs::set_permissions(&mute, fs::Permissions::from_mode(0o755)).unwrap();
    mute
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn sandboxctl_on_path() {
    check(
        "ops-path",
        |fixture| {
            let sandbox = fixture.try_start(
                &fixture.run,
                "ops",
                &fixture.sandboxd,
                &image(),
                Some(OpPayloadLimit::NONE),
                false,
            );
            let mut sandbox = sandbox.unwrap();
            let executable = Mode::new(0o755);
            let put = [
                Put::File(relative("sandboxctl"), executable, b"#!/bin/sh\nexit 99\n"),
                Put::File(
                    relative("caller"),
                    executable,
                    b"#!/bin/sh\nexec sandboxctl ops\n",
                ),
            ];
            let home = "/pumpkin/home";
            sandbox
                .session
                .put(&absolute(home), Root::Kept, put, hung())
                .unwrap();
            let mut lines = Vec::new();
            for (program, cwd, path) in [
                ("sandboxctl", "/workspace", "PATH=/pumpkin/home"),
                ("caller", "/workspace", "PATH=/pumpkin/home"),
                ("caller", home, "PATH="),
            ] {
                let launch = Launch {
                    argv: Argv::try_from([program, "ops"].map(str::to_owned).to_vec()).unwrap(),
                    cwd: absolute(cwd),
                    env: Env::try_from(vec![EnvVar::try_from(path.to_owned()).unwrap()]).unwrap(),
                    ..launch(1, "")
                };
                sandbox.session.start(launch, hung()).unwrap();
                let (status, asked) = serve(&mut sandbox, &[]);
                lines.push(format!("{path} {program} in {cwd}: {status:?}, {asked:?}"));
            }
            lines
        },
        &expect![[r#"
            PATH=/pumpkin/home sandboxctl in /workspace: Code(0), ["ops"]
            PATH=/pumpkin/home caller in /workspace: Code(0), ["ops"]
            PATH= caller in /pumpkin/home: Code(0), ["ops"]"#]],
    );
}

// `sandboxd` closes the control socket's directory to all but the role's user, and `sandboxctl` is
// read-only, so writing it fails the last command.
#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the script and the snapshot"
)]
fn ops() {
    check(
        "ops",
        |fixture| {
            let payload = payload();
            let limit = OpPayloadLimit::try_from(u64::try_from(payload.len()).unwrap()).unwrap();
            let (sandboxd, ops) = (&fixture.sandboxd, Some(limit));
            let sandbox = fixture.try_start(&fixture.run, "ops", sandboxd, &image(), ops, false);
            let mut sandbox = sandbox.unwrap();
            let session = &mut sandbox.session;
            let put = [Put::File(relative("payload"), file_mode(), &payload)];
            session
                .put(&absolute("/pumpkin/home"), Root::Kept, put, hung())
                .unwrap();
            let script = format!(
                r#"{CTL}
                cp payload big && printf '!' >> big && ln -s payload link
                ctl ops
                ctl ops --text
                ctl call train
                /.pumpkin/bin/sandboxctl ops > /dev/full; echo "\$ sandboxctl ops > /dev/full: exit $?"
                ctl call train payload
                ctl call submit ../home/payload --arg finalize=true
                ctl call submit payload
                ctl call train link
                ctl status 1
                ctl status 2
                ctl status 3
                ctl call train big
                ctl call gpu.open
                ctl call gpu.open --seconds 30
                ctl call gpu.open --seconds 0
                ctl call gpu.run 0 --timeout 5 -- echo -n hi
                ctl call gpu.run 0 -- sh -c true
                ctl call gpu.status 0
                ctl call gpu.put 0 payload /work/in
                ctl call gpu.put 0 payload /work/in --replace
                ctl call gpu.get 0 /work/out ../got
                ctl call gpu.run 0 --container scheduler -- true
                ctl call gpu.put 0 payload /work/in --container scheduler
                ctl call gpu.get 0 /work/out ../got --container scheduler
                ctl call gpu.put 0 payload work
                ctl call gpu.close 0
                ctl call gpu.run 0
                ctl call gpu.close
                echo "control socket's directory: $(ls -ld /pumpkin/sandboxctl | cut -c1-10); TCP listeners: $(awk '$4 == "0A"' /proc/net/tcp /proc/net/tcp6 | wc -l)"
                echo > /.pumpkin/bin/sandboxctl"#
            );
            session.start(launch(1, &script), hung()).unwrap();
            let (status, arrived) = serve(&mut sandbox, &payload);
            let mut lines = vec![format!("{status:?}")];
            lines.extend(log(fixture, &mut sandbox));
            lines.extend(arrived.iter().map(|arrived| format!("owner: {arrived}")));
            lines
        },
        &expect![[r#"
            Code(1)
            $ sandboxctl ops: exit 0
              {"kind":"ops","role":"agent","remaining_seconds":0,"resources":{"cpu_millis":1,"memory_bytes":1},"grants":[]}
            $ sandboxctl ops --text: exit 0
              Sandbox commands for role agent
            Work time upper bound: 0 seconds. Run `sandboxctl ops` for current limits.
            $ sandboxctl call train: exit 0
              {"kind":"call","job":1,"remaining":{"calls":1,"seconds":null}}
            $ sandboxctl ops > /dev/full: exit 0
            $ sandboxctl call train payload: exit 0
              {"kind":"call","job":1,"remaining":{"calls":1,"seconds":null}}
            $ sandboxctl call submit ../home/payload --arg finalize=true: exit 0
              {"kind":"call","returned":{"state":"accepted"},"remaining_seconds":60}
            $ sandboxctl call submit payload: exit 0
              {"kind":"call","returned":{"state":"stored"},"remaining_seconds":60}
            $ sandboxctl call train link: exit 0
              {"kind":"call","job":1,"remaining":{"calls":1,"seconds":null}}
            $ sandboxctl status 1: exit 0
              {"kind":"status","job":1,"state":"completed","returned":{"score":1},"remaining":{"calls":1,"seconds":null}}
            $ sandboxctl status 2: exit 2
              {"kind":"status","job":2,"state":"errored","failure":{"code":"call_timeout","message":"the call ran past its timeout"},"remaining":{"calls":1,"seconds":null}}
            $ sandboxctl status 3: exit 1
              {"kind":"refused","message":"there is no job 3: name one a call returned"}
            $ sandboxctl call train big: exit 1
              {"kind":"refused","message":"the payload is 2621441 bytes, more than the limit of 2621440: send at most 2621440"}
            $ sandboxctl call gpu.open: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.open --seconds 30: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.open --seconds 0: exit 1
              sandboxctl: `0` is not a lease's time: give a whole number of seconds, 1 or more
            $ sandboxctl call gpu.run 0 --timeout 5 -- echo -n hi: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.run 0 -- sh -c true: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.status 0: exit 0
              {"kind":"lease_status","lease":0,"state":"ready","elapsed_seconds":5,"busy_seconds":3,"idle_seconds":1,"failure":null,"last":{"kind":"command","command":0,"end":{"exited":{"code":0}},"stdout":"hi","stderr":""},"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.put 0 payload /work/in: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.put 0 payload /work/in --replace: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.get 0 /work/out ../got: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.run 0 --container scheduler -- true: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.put 0 payload /work/in --container scheduler: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.get 0 /work/out ../got --container scheduler: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.put 0 payload work: exit 1
              sandboxctl: `work` is a path in the runner, which needs a whole one: start it with `/`
            $ sandboxctl call gpu.close 0: exit 0
              {"kind":"lease","lease":0,"remaining":{"instances":0,"instance_seconds":60,"cumulative_seconds":null,"commands":3}}
            $ sandboxctl call gpu.run 0: exit 1
              sandboxctl: `gpu.run 0` is no session op: give `gpu.open [--seconds <seconds>]`, `gpu.run <lease> [--container <name>] [--timeout <seconds>] -- <program> [<arg>...]`, `gpu.put <lease> <tree> <to> [--container <name>] [--replace]`, `gpu.get <lease> <from> <to> [--container <name>]`, `gpu.status <lease>` or `gpu.close <lease>`
            $ sandboxctl call gpu.close: exit 1
              sandboxctl: `gpu.close` is no session op: give `gpu.open [--seconds <seconds>]`, `gpu.run <lease> [--container <name>] [--timeout <seconds>] -- <program> [<arg>...]`, `gpu.put <lease> <tree> <to> [--container <name>] [--replace]`, `gpu.get <lease> <from> <to> [--container <name>]`, `gpu.status <lease>` or `gpu.close <lease>`
            control socket's directory: drwx------; TCP listeners: 0
            stderr: sh: can't create /.pumpkin/bin/sandboxctl: Read-only file system
            owner: ops
            owner: ops
            owner: call train {}: 0 bytes, intact: false
            owner: ops
            owner: call train {}: 2621440 bytes, intact: true
            owner: call submit {Name("finalize"): "true"}: 2621440 bytes, intact: true
            owner: call submit {}: 2621440 bytes, intact: true
            owner: call train {}: 2621440 bytes, intact: true
            owner: status 1
            owner: status 2
            owner: status 3
            owner: refused Call { grant: Name("train"), arguments: {} }, over 2621440 bytes
            owner: gpu.open None
            owner: gpu.open Some(30)
            owner: gpu.run 0: ["echo","-n","hi"], Some(5)
            owner: gpu.run 0: ["sh","-c","true"], None
            owner: gpu.status 0
            owner: gpu.put 0: /pumpkin/home/payload to /work/in, replace false
            owner: gpu.put 0: /pumpkin/home/payload to /work/in, replace true
            owner: gpu.get 0: /work/out to /pumpkin/got
            owner: gpu.run 0 in scheduler: ["true"], None
            owner: gpu.put 0 in scheduler: /pumpkin/home/payload to /work/in, replace false
            owner: gpu.get 0 in scheduler: /work/out to /pumpkin/got
            owner: gpu.close 0"#]],
    );
}

// A refused call fails its caller alone, so that the session serves the next; `/proc/1/mem` can't
// be opened, as `sandboxd` is non-dumpable.
#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the script and its snapshot"
)]
fn refused_calls() {
    check(
        "refused",
        |fixture| {
            let ops = Some(OpPayloadLimit::try_from(64).unwrap());
            let (sandboxd, image) = (&fixture.sandboxd, image());
            let sandbox = fixture.try_start(&fixture.run, "refused", sandboxd, &image, ops, false);
            let mut sandbox = sandbox.unwrap();
            // The second `sandboxd`'s session, at a socket moved to where the sandbox dials.
            let name = Name::try_from("second".to_owned()).unwrap();
            let (_, second) = fixture.sockets.listen(&name).unwrap();
            let issued = fixture.dir.join("sockets/second").join(SOCKET_NAME);
            fs::rename(issued, fixture.dir.join("sockets/refused/second")).unwrap();
            let script = format!(
                r#"{CTL}
                truncate -s {huge} huge
                mkfifo fifo
                ctl call submit huge
                ctl call train missing
                ctl call train .
                ctl call train fifo
                ctl call train /proc/1/mem
                ctl call train ''
                ctl call Train huge
                ctl status soon
                ctl call train one two
                ctl call train --seconds 5 huge
                ctl call submit huge --arg finalize
                ctl call submit huge --arg a=1 --arg a=2
                ctl call gpu.open --wait 1
                ctl call gpu.open --arg a=1
                ctl status 1
                second=$(/.pumpkin/sandboxd /.pumpkin/gateway/second --ops 2>&1)
                echo "a second sandboxd: exit $?: $second""#,
                huge = MAX_OP_PAYLOAD_BYTES + 1,
            );
            sandbox.session.start(launch(1, &script), hung()).unwrap();
            // Open `second` concurrently; the command inside `serve` blocks on it.
            let (status, arrived) = thread::scope(|scope| {
                let second = scope.spawn(move || sandbox::open(second, hung(), None, false));
                let served = serve(&mut sandbox, &[]);
                drop(second.join().unwrap().unwrap());
                served
            });
            let mut lines = vec![format!("{status:?}")];
            lines.extend(log(fixture, &mut sandbox));
            lines.extend(arrived.iter().map(|arrived| format!("owner: {arrived}")));
            lines
        },
        &expect![[r#"
            Code(0)
            $ sandboxctl call submit huge: exit 1
              sandboxctl: /pumpkin/home/huge holds more than 67108864 bytes: send at most that
            $ sandboxctl call train missing: exit 1
              sandboxctl: missing: No such file or directory (os error 2): name a file this user can reach
            $ sandboxctl call train .: exit 1
              sandboxctl: /pumpkin/home is not a regular file: name one
            $ sandboxctl call train fifo: exit 1
              sandboxctl: /pumpkin/home/fifo is not a regular file: name one
            $ sandboxctl call train /proc/1/mem: exit 1
              sandboxctl: /proc/1/mem: Permission denied (os error 13)
            $ sandboxctl call train : exit 1
              sandboxctl: the payload file's path is empty: name a file
            $ sandboxctl call Train huge: exit 1
              sandboxctl: `Train` is not a valid name: use 1 to 64 characters from a-z, 0-9, `_` and `-`, starting with a letter
            $ sandboxctl status soon: exit 1
              sandboxctl: `soon` is not a job: name one by the number a call returned
            $ sandboxctl call train one two: exit 1
              sandboxctl: `train` takes at most one payload file: call it as `sandboxctl call train [<file>] [--arg <name>=<value>]… [--wait <seconds>]`
            $ sandboxctl call train --seconds 5 huge: exit 1
              sandboxctl: `train` takes at most one payload file: call it as `sandboxctl call train [<file>] [--arg <name>=<value>]… [--wait <seconds>]`
            $ sandboxctl call submit huge --arg finalize: exit 1
              sandboxctl: `--arg finalize` has no `=`: give it as `--arg <name>=<value>`
            $ sandboxctl call submit huge --arg a=1 --arg a=2: exit 1
              sandboxctl: `--arg a=2` names an arg given already: give each arg once
            $ sandboxctl call gpu.open --wait 1: exit 1
              sandboxctl: a session's `open` takes no `--wait`: give its own words and flags
            $ sandboxctl call gpu.open --arg a=1: exit 1
              sandboxctl: a session's `open` takes no `--arg`: give its own words and flags
            $ sandboxctl status 1: exit 0
              {"kind":"status","job":1,"state":"completed","returned":{"score":1},"remaining":{"calls":1,"seconds":null}}
            a second sandboxd: exit 1: sandboxd: serving ops failed: the control socket's directory /pumpkin/sandboxctl can't be made: File exists (os error 17): expected nothing there yet, in a directory this user can write to
            owner: status 1"#]],
    );
}

// A payload's file is read in its caller's turn, so one replaced by a symbolic link while its
// caller waits is refused, as `sandboxd` opens no link.
#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn turns() {
    check(
        "turns",
        |fixture| {
            let ops = Some(OpPayloadLimit::try_from(64).unwrap());
            let sandboxd = &fixture.sandboxd;
            let sandbox = fixture.try_start(&fixture.run, "turns", sandboxd, &image(), ops, false);
            let mut sandbox = sandbox.unwrap();
            let script = r#"
                exec 2>&1
                ctl=/.pumpkin/bin/sandboxctl
                sent() { until grep -q '(sandboxctl) S' /proc/$1/stat; do sleep 0.01; done; }
                $ctl status 1 & first=$!
                until [ -e ../in/held ]; do sleep 0.01; done
                kill $first; wait $first 2>/dev/null
                echo "the caller of status 1, which left with its op in flight: exit $?"
                $ctl status 4 & sent $!; kill $!; wait $! 2>/dev/null
                echo "the caller of status 4, which left as it waited its turn: exit $?"
                printf ledger > payload && cp payload swapped
                stalled=$($ctl call train payload --wait 1 2>&1)
                echo "waiting on the held connection: exit $?: $stalled"
                $ctl status 2 > 2.out 2>&1 & second=$!
                $ctl status 3 > 3.out 2>&1 & third=$!
                $ctl call train swapped > swapped.out 2>&1 & fourth=$!
                sent $second; sent $third; sent $fourth
                ln -sf payload swapped
                touch ready
                wait $second; echo "status 2: exit $?: $(cat 2.out)"
                wait $third; echo "status 3: exit $?: $(cat 3.out)"
                wait $fourth; echo "call train swapped: exit $?: $(cat swapped.out)"
                ninth=$($ctl status 9 2>&1); echo "status 9: exit $?: $ninth""#;
            // The owner holds the first op, and puts `in/held`, while the other callers arrive. In
            // the script, `sent` waits until a caller's `sandboxctl` sleeps, which it does only as
            // it waits for its answer, since connecting to a Unix socket waits only on a full
            // backlog. Once each has sent its call, the script touches `ready`, which the second
            // command waits for, and the owner answers the first op.
            let session = &mut sandbox.session;
            session.start(launch(1, script), hung()).unwrap();
            let Notice::Op(first) = session.next(by()).unwrap() else {
                panic!("expected the first op")
            };
            let held = [Put::Dir(relative("held"), dir_mode())];
            sandbox
                .session
                .put(&absolute("/pumpkin/in"), Root::Kept, held, hung())
                .unwrap();
            let probe = launch(2, "until [ -e ready ]; do sleep 0.01; done");
            assert_eq!(
                sandbox.session.probe(probe, by()).unwrap(),
                ExitStatus::Code(0)
            );
            // No op can arrive while the first is in flight.
            let mut arrived = vec![reply(&mut sandbox.session, first, &[])];
            let (status, rest) = serve(&mut sandbox, &[]);
            arrived.extend(rest);
            // The callers of status 2 and 3 may take their turns in either order.
            arrived.sort();
            let mut lines = vec![format!("{status:?}")];
            lines.extend(log(fixture, &mut sandbox));
            lines.extend(arrived.iter().map(|arrived| format!("owner: {arrived}")));
            lines
        },
        &expect![[r#"
            Code(0)
            the caller of status 1, which left with its op in flight: exit 143
            the caller of status 4, which left as it waited its turn: exit 143
            waiting on the held connection: exit 124: sandboxctl: wait expired before the reply: the call may have started
            status 2: exit 2: {"kind":"status","job":2,"state":"errored","failure":{"code":"call_timeout","message":"the call ran past its timeout"},"remaining":{"calls":1,"seconds":null}}
            status 3: exit 1: {"kind":"refused","message":"there is no job 3: name one a call returned"}
            call train swapped: exit 1: sandboxctl: /pumpkin/home/swapped: Symbolic link loop (os error 40)
            status 9: exit 1: {"kind":"refused","message":"there is no job 9: name one a call returned"}
            owner: status 1
            owner: status 2
            owner: status 3
            owner: status 9"#]],
    );
}

#[test]
#[ignore = "needs containerd: run cargo xtask live containerd"]
fn model_endpoint() {
    check(
        "model",
        |fixture| {
            let ops = Some(OpPayloadLimit::try_from(64).unwrap());
            let sandboxd = &fixture.sandboxd;
            let sandbox = fixture.try_start(&fixture.run, "model", sandboxd, &image(), ops, true);
            let mut sandbox = sandbox.unwrap();
            let script = format!(
                r#"
                awk '$2 ~ /:{MODEL_PORT:04X}$/ && $4 == "0A" {{ print "listening on", $2 }}' /proc/net/tcp
                post() {{ printf "$1" | nc -w 30 127.0.0.1 {MODEL_PORT} | tr -d '\r' | tr '\n' '|'; echo; }}
                for n in 1 2 3 4 5 6 7 8; do post 'POST /held HTTP/1.1\r\n\r\n' > flight-$n & held="$held $!"; done
                wait $held
                echo "the flight: $(grep -l ' 200 ' flight-* | wc -l) answered; $(grep -h ' 503 ' flight-*)"
                writing() {{ awk '$2 ~ /:{MODEL_PORT:04X}$/ && ($4 == "01" || $4 == "08") {{ found = 1 }} END {{ exit !found }}' /proc/net/tcp; }}
                late() {{ printf 'POST /late HTTP/1.1\r\n\r\n'; until [ -e ../in/late ]; do sleep 0.01; done; printf x; }}
                echo "a body past the client's buffers, with a byte sent late: $(late | nc -w 30 127.0.0.1 {MODEL_PORT} | {{ until [ -e ../in/late ] && ! writing; do sleep 0.01; done; wc -c; }}) bytes"
                post 'POST /responses HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{{"model":"m"}}'
                post 'POST /responses HTTP/1.1\r\nContent-Length: 2\r\n\r\n{{}}'
                post 'GET /models HTTP/1.1\r\nAccept:  */*  \r\n\r\n'
                echo "ended without a head: [$(post 'POST /headless HTTP/1.1\r\n\r\n')]"
                echo "answered 204, then cut short: [$(post 'POST /empty HTTP/1.9\r\nContent-Length: 2\r\n\r\n{{}}')]"
                echo "answered 103, an interim status: [$(post 'POST /interim HTTP/1.1\r\n\r\n')]"
                post 'HEAD /models HTTP/1.1\r\n\r\n'
                post 'POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n'
                post 'POST /responses HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 1\r\n\r\n'
                post 'POST /responses HTTP/1.1\r\nContent-Length: +0\r\n\r\n'
                post 'POST /responses HTTP/1.1\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\n\r\n'
                post 'POST /responses HTTP/1.1\r\nContent-Length: {over}\r\n\r\n'
                post 'HEAD /models HTTP/1.0\r\n\r\n'
                post 'POST /responses HTTP/1.0\r\n\r\n'
                post "GET / HTTP/1.1\r\nx: $(head -c {pad} /dev/zero | tr '\0' a)""#,
                over = MAX_MODEL_REQUEST_BYTES + 1,
                // A head of 16 KiB, the endpoint's bound, with no end: all of it is read, so the
                // refusal reaches the client before the connection closes.
                pad = (16 << 10) - "GET / HTTP/1.1\r\nx: ".len(),
            );
            let session = &mut sandbox.session;
            session.start(launch(1, &script), hung()).unwrap();
            let mut asked = hold_flight(&mut sandbox);
            asked.push(respond_late(&mut sandbox));
            let (status, rest) = serve(&mut sandbox, &[]);
            asked.extend(rest);
            let mut lines = vec![format!("{status:?}")];
            lines.extend(log(fixture, &mut sandbox));
            lines.extend(asked);
            lines
        },
        &expect![[r#"
            Code(0)
            listening on 0100007F:2BE3
            the flight: 7 answered; HTTP/1.1 503 Service Unavailable|content-type: application/json|content-length: 86|connection: close||{"error":{"message":"7 model requests are in flight already: wait for one to finish"}}
            a body past the client's buffers, with a byte sent late: 1048657 bytes
            HTTP/1.1 200 OK|content-type: text/event-stream|transfer-encoding: chunked|connection: close||9|data: 1|||9|data: 2|||0||
            HTTP/1.1 200 OK|content-type: text/event-stream|transfer-encoding: chunked|connection: close||9|data: 1|||
            HTTP/1.1 404 Not Found|content-type: application/json|transfer-encoding: chunked|connection: close||9|data: 1|||0||
            ended without a head: []
            answered 204, then cut short: []
            answered 103, an interim status: []
            HTTP/1.1 200 OK|content-type: text/event-stream|connection: close||
            HTTP/1.1 411 Length Required|content-type: application/json|content-length: 82|connection: close||{"error":{"message":"a chunked body is refused: send its content-length instead"}}
            HTTP/1.1 400 Bad Request|content-type: application/json|content-length: 70|connection: close||{"error":{"message":"the content-length is not one number: send one"}}
            HTTP/1.1 400 Bad Request|content-type: application/json|content-length: 70|connection: close||{"error":{"message":"the content-length is not one number: send one"}}
            HTTP/1.1 411 Length Required|content-type: application/json|content-length: 82|connection: close||{"error":{"message":"a chunked body is refused: send its content-length instead"}}
            HTTP/1.1 413 Content Too Large|content-type: application/json|content-length: 73|connection: close||{"error":{"message":"the body is 67108865 bytes: send at most 67108864"}}
            HTTP/1.1 426 Upgrade Required|content-type: application/json|upgrade: HTTP/1.1|connection: upgrade|content-length: 72|connection: close||
            HTTP/1.1 426 Upgrade Required|content-type: application/json|upgrade: HTTP/1.1|connection: upgrade|content-length: 72|connection: close||{"error":{"message":"the request's version is HTTP/1.0: send HTTP/1.1"}}
            HTTP/1.1 431 Request Header Fields Too Large|content-type: application/json|content-length: 89|connection: close||{"error":{"message":"the request's head holds more than 16384 bytes: send at most that"}}
            owner: POST /held [] "", held
            owner: POST /late [] ""
            owner: POST /responses [("host", "x"), ("content-type", "application/json"), ("content-length", "13")] "{\"model\":\"m\"}"
            owner: POST /responses [("content-length", "2")] "{}"
            owner: GET /models [("accept", "*/*")] ""
            owner: POST /headless [] "": InvalidInput
            owner: POST /empty [("content-length", "2")] "{}"
            owner: POST /interim [] ""
            owner: HEAD /models [] """#]],
    );
}

fn hold_flight(sandbox: &mut Started) -> Vec<String> {
    let held: Vec<_> = (0..MAX_MODEL_REQUESTS_IN_FLIGHT)
        .map(|_| sandbox.session.next(by()).unwrap())
        .collect();
    let refused = "until grep -qs ' 503 ' flight-*; do sleep 0.01; done";
    assert_eq!(
        sandbox.session.probe(launch(2, refused), by()).unwrap(),
        ExitStatus::Code(0)
    );
    let mut asked: Vec<String> = held
        .into_iter()
        .map(|notice| respond(&mut sandbox.session, notice))
        .collect();
    asked.dedup();
    asked.iter().map(|line| format!("{line}, held")).collect()
}

fn respond_late(sandbox: &mut Started) -> String {
    // `sandboxd` has read the request, and reads no further, so the byte the client sends once
    // told to waits unread in `sandboxd`'s queue, where the command finds it.
    let incoming = sandbox.session.next(by()).unwrap();
    let late = [Put::Dir(relative("late"), dir_mode())];
    sandbox
        .session
        .put(&absolute("/pumpkin/in"), Root::Kept, late, hung())
        .unwrap();
    let unread = format!(
        "until awk '$2 ~ /:{MODEL_PORT:04X}$/ && $4 != \"0A\" && $5 !~ /:0+$/ {{ found = 1 }} \
         END {{ exit !found }}' /proc/net/tcp; do sleep 0.01; done"
    );
    assert_eq!(
        sandbox.session.probe(launch(3, &unread), by()).unwrap(),
        ExitStatus::Code(0)
    );
    respond(&mut sandbox.session, incoming)
}

fn respond(client: &mut SandboxClient, notice: Notice) -> String {
    let Notice::Model { number, request } = notice else {
        panic!("expected a model request, got {notice:?}");
    };
    let body = String::from_utf8_lossy(&request.body);
    let mut asked = format!(
        "owner: {} {} {:?} {body:?}",
        request.method, request.path, request.headers
    );
    let by = hung();
    let data = |client: &SandboxClient, bytes: &[u8]| {
        let frame = client.channel.model_data(number, bytes).unwrap();
        client.send(&frame, by).unwrap();
    };
    let cut = match request.path.as_str() {
        "/headless" => {
            let headers = vec![("x-pad".to_owned(), "a".repeat(MAX_MESSAGE_BYTES))];
            let refused = client
                .channel
                .model_response(number, 200, headers)
                .unwrap_err();
            asked = format!("{asked}: {:?}", refused.kind());
            true
        }
        "/late" => {
            let head = client
                .channel
                .model_response(number, 200, Vec::new())
                .unwrap();
            client.send(&head, by).unwrap();
            data(client, &vec![b'a'; 1 << 20]);
            false
        }
        "/interim" => {
            // An interim head is invalid. Send it directly to exercise sandboxd's refusal.
            let head = ToSandbox::ModelResponse {
                request: number,
                status: 103,
                headers: vec![],
            };
            client
                .send(&frame::encode(&head, &[]).unwrap(), by)
                .unwrap();
            true
        }
        path => {
            let (status, kind) = match (request.method.as_str(), path) {
                (_, "/empty") => (204, "text/event-stream"),
                ("GET", _) => (404, "application/json"),
                _ => (200, "text/event-stream"),
            };
            let headers = vec![
                ("content-type".into(), kind.into()),
                ("Content-Length".into(), "1".into()),
            ];
            let head = client
                .channel
                .model_response(number, status, headers)
                .unwrap();
            client.send(&head, by).unwrap();
            data(client, b"data: 1\n\n");
            if !body.is_empty() && body != "{}" {
                data(client, b"data: 2\n\n");
            }
            body == "{}"
        }
    };
    let end = client.channel.model_end(number, cut).unwrap();
    client.send(&end, by).unwrap();
    client.channel.model_end_sent(number).unwrap();
    asked
}

fn log(fixture: &Fixture, sandbox: &mut Started) -> Vec<String> {
    collect(fixture, sandbox, "log");
    let stdout = fs::read_to_string(fixture.dir.join("collected-log/1.stdout")).unwrap();
    let stderr = fs::read_to_string(fixture.dir.join("collected-log/1.stderr")).unwrap();
    let stderr = (!stderr.is_empty()).then(|| format!("stderr: {}", stderr.trim_end()));
    stdout.lines().map(str::to_owned).chain(stderr).collect()
}

// Bytes that are no UTF-8, 2.5 MiB of them.
fn payload() -> Vec<u8> {
    (0..5 << 19)
        .map(|n: u32| n.to_le_bytes()[0] | 0x80)
        .collect()
}

fn reply(session: &mut SandboxClient, arrival: Complete, payload: &[u8]) -> String {
    let incoming = match arrival {
        Complete::Op(incoming) => incoming,
        Complete::Refused(refused) => {
            let asked = format!(
                "refused {:?}, over {} bytes",
                refused.call(),
                refused.payload_limit().bytes()
            );
            let frame = session.channel.refuse(refused).unwrap();
            session.send(&frame, hung()).unwrap();
            session.channel.reply_sent();
            return asked;
        }
    };
    let remaining = Remaining {
        calls: Some(1),
        seconds: None,
    };
    let intact = |bytes: &[u8]| format!("{} bytes, intact: {}", bytes.len(), bytes == payload);
    let (asked, answer) = match &incoming.call {
        OpCall::Ops => {
            let resources = Resources {
                cpu_millis: NonZeroU64::MIN,
                memory_bytes: NonZeroU64::MIN,
            };
            let ops = OpsReply {
                role: Name::from_static("agent"),
                remaining_seconds: 0,
                resources,
                grants: Vec::new(),
            };
            ("ops".to_owned(), OpReply::Ops(ops))
        }
        OpCall::Call {
            grant: function,
            arguments,
        } => {
            let asked = format!(
                "call {function} {arguments:?}: {}",
                intact(&incoming.payload)
            );
            let reply = if function.as_str() == "train" {
                CallReply::Job(JobReply { job: 1, remaining })
            } else {
                let returned = if arguments
                    .get(&Name::from_static("finalize"))
                    .is_some_and(|value| value == "true")
                {
                    Receipt::Accepted
                } else {
                    Receipt::Stored
                };
                CallReply::Output(OutputReply {
                    returned,
                    remaining_seconds: 60,
                })
            };
            (asked, OpReply::Call(reply))
        }
        &OpCall::Status { job } => (format!("status {job}"), status(job, remaining)),
        OpCall::Session { grant, op } => session_reply(grant, op),
    };
    let answer = session.channel.reply(incoming.reply, answer).unwrap();
    assert!(answer.too_long.is_none());
    session.send(&answer.frame, hung()).unwrap();
    session.channel.reply_sent();
    asked
}

/// Lease `lease`, and the container of its runner that an op names, unless that is `main`.
fn in_container(lease: u64, container: &Container) -> String {
    match container {
        Container::Main => lease.to_string(),
        Container::Companion(name) => format!("{lease} in {name}"),
    }
}

fn session_reply(grant: &Name, op: &SessionOp) -> (String, OpReply) {
    match op {
        SessionOp::Open { instance_seconds } => {
            (format!("{grant}.open {instance_seconds:?}"), leased(0))
        }
        SessionOp::Run {
            lease,
            container,
            argv,
            timeout_seconds,
        } => {
            let asked = format!(
                "{grant}.run {}: {}, {timeout_seconds:?}",
                in_container(*lease, container),
                serde_json::json!(argv)
            );
            (asked, leased(*lease))
        }
        SessionOp::Put {
            lease,
            container,
            tree,
            to,
            replace,
        } => (
            format!(
                "{grant}.put {}: {tree} to {to}, replace {replace}",
                in_container(*lease, container)
            ),
            leased(*lease),
        ),
        SessionOp::Get {
            lease,
            container,
            from,
            to,
        } => (
            format!(
                "{grant}.get {}: {from} to {to}",
                in_container(*lease, container)
            ),
            leased(*lease),
        ),
        &SessionOp::Status { lease } => {
            let command = CommandStatus {
                command: 0,
                end: Some(CommandEnd::Exited(ExitStatus::Code(0))),
                stdout: "hi".to_owned(),
                stderr: String::new(),
            };
            let status = LeaseStatusReply {
                lease,
                state: LeaseState::Ready,
                elapsed_seconds: 5,
                busy_seconds: 3,
                idle_seconds: 1,
                failure: None,
                last: Some(Last::Command(command)),
                remaining: LEASE_LEFT,
            };
            (
                format!("{grant}.status {lease}"),
                OpReply::LeaseStatus(status),
            )
        }
        &SessionOp::Close { lease } => (format!("{grant}.close {lease}"), leased(lease)),
    }
}

const LEASE_LEFT: LeaseRemaining = LeaseRemaining {
    instances: 0,
    instance_seconds: 60,
    cumulative_seconds: None,
    commands: Some(3),
};

fn leased(lease: u64) -> OpReply {
    OpReply::Lease(LeaseReply {
        lease,
        remaining: LEASE_LEFT,
    })
}

fn status(job: u64, remaining: Remaining) -> OpReply {
    let state = match job {
        1 => {
            let returned = Returned::from_iter([("score".to_owned(), 1.into())]);
            JobState::Completed {
                returned,
                model_requests_over_budget: None,
            }
        }
        2 => {
            let failure = Failure {
                code: FailureCode::CallTimeout,
                message: "the call ran past its timeout".to_owned(),
            };
            JobState::Errored {
                failure,
                model_requests_over_budget: None,
            }
        }
        _ => {
            let message = format!("there is no job {job}: name one a call returned");
            return OpReply::refused(message);
        }
    };
    OpReply::Status(StatusReply {
        job,
        state,
        remaining,
    })
}
