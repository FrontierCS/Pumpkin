#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use containerd::proto::{
    AUTH_TYPE_CREDENTIALS, Any, AuthRequest, AuthResponse, CreateContainerResponse,
    CreateLeaseRequest, CreateLeaseResponse, CreateTaskResponse, DeleteLeaseRequest, Descriptor,
    Empty, GetImageResponse, Image, Lease, ListImagesResponse, Mount, OciRegistry,
    PrepareSnapshotResponse, ReadContentRequest, ReadContentResponse, StartResponse, StreamInit,
    TYPE_URL_AUTH_REQUEST, TYPE_URL_AUTH_RESPONSE, TYPE_URL_STREAM_INIT, TransferRequest,
    VersionResponse,
};
use containerd::{
    Client, MANIFEST_MEDIA_TYPES, NetworkMode, Platform, PullAuth, RunConfig, format_grpc_timeout,
};
use prost::Message as _;
use schema::ir::AbsolutePath;
use stdx::process::{self, Bound, Echo, Environment, Run};
use test_support::TestDir;

const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const FRAME_DATA: u8 = 0x0;
const FRAME_HEADERS: u8 = 0x1;
const FRAME_RST_STREAM: u8 = 0x3;
const FRAME_SETTINGS: u8 = 0x4;
const FRAME_PING: u8 = 0x6;
const FRAME_GOAWAY: u8 = 0x7;
const FRAME_WINDOW_UPDATE: u8 = 0x8;
const FRAME_CONTINUATION: u8 = 0x9;

const FLAG_END_STREAM: u8 = 0x01;
const FLAG_ACK: u8 = 0x01;
const FLAG_END_HEADERS: u8 = 0x04;
const FLAG_PADDED: u8 = 0x08;
const FLAG_PRIORITY: u8 = 0x20;

struct RawFrame {
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

fn read_frame(stream: &mut UnixStream) -> io::Result<RawFrame> {
    let mut hdr = [0_u8; 9];
    stream.read_exact(&mut hdr)?;
    let len = (usize::from(hdr[0]) << 16) | (usize::from(hdr[1]) << 8) | usize::from(hdr[2]);
    let mut payload = vec![0_u8; len];
    stream.read_exact(&mut payload)?;
    Ok(RawFrame {
        frame_type: hdr[3],
        flags: hdr[4],
        stream_id: u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]),
        payload,
    })
}

fn append_frame(buf: &mut Vec<u8>, frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) {
    let len_bytes = u32::try_from(payload.len()).unwrap().to_be_bytes();
    buf.extend_from_slice(&len_bytes[1..4]);
    buf.push(frame_type);
    buf.push(flags);
    buf.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    buf.extend_from_slice(payload);
}

fn write_frame(
    stream: &mut UnixStream,
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(9 + payload.len());
    append_frame(&mut buf, frame_type, flags, stream_id, payload);
    stream.write_all(&buf)
}

fn finish_conn(mut stream: UnixStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0_u8; 256];
    while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
}

fn read_client_preface(stream: &mut UnixStream) -> io::Result<()> {
    let mut preface = [0_u8; 24];
    stream.read_exact(&mut preface)?;
    assert_eq!(&preface, CLIENT_PREFACE);
    let settings = read_frame(stream)?;
    assert_eq!(settings.frame_type, FRAME_SETTINGS);
    assert_eq!(settings.flags, 0);
    write_frame(stream, FRAME_SETTINGS, FLAG_ACK, 0, &[])?;
    write_frame(stream, FRAME_SETTINGS, 0, 0, &[])
}

fn accept_h2(listener: &UnixListener) -> UnixStream {
    let (mut conn, _) = listener.accept().unwrap();
    read_client_preface(&mut conn).unwrap();
    conn
}

fn serve_cleanup(listener: &UnixListener) {
    use containerd::proto::{Container, GetContainerResponse, SnapshotKey};

    serve_version_conn(listener, "v2.0.0");
    for attempt in 0..5 {
        let mut conn = accept_h2(listener);
        let get = next_rpc(&mut conn, "containers.v1.Containers/Get");
        let container = Container {
            id: "box".into(),
            snapshotter: "overlayfs".into(),
            snapshot_key: "rootfs".into(),
            labels: BTreeMap::from([(
                "owner".into(),
                if attempt == 0 { "other" } else { "ours" }.into(),
            )]),
            ..Container::default()
        };
        send_unary_ok(
            &mut conn,
            get.stream_id,
            &GetContainerResponse {
                container: Some(container),
            },
        )
        .unwrap();
        if attempt > 0 {
            let task = next_rpc(&mut conn, "tasks.v1.Tasks/Get");
            send_grpc_error(&mut conn, task.stream_id, 5, "no task");
            let delete = next_rpc(&mut conn, "tasks.v1.Tasks/Delete");
            if attempt == 1 {
                send_grpc_error(&mut conn, delete.stream_id, 14, "shim shutdown failed");
                finish_conn(conn);
                continue;
            }
            if attempt == 2 {
                send_unary_ok(&mut conn, delete.stream_id, &Empty {}).unwrap();
            } else {
                send_grpc_error(&mut conn, delete.stream_id, 5, "already deleted");
                let check = next_rpc(&mut conn, "tasks.v1.Tasks/Get");
                send_grpc_error(&mut conn, check.stream_id, 5, "gone");
            }
            let snapshot = next_rpc(&mut conn, "snapshots.v1.Snapshots/Remove");
            let key = SnapshotKey::decode(snapshot.body.as_slice()).unwrap();
            assert_eq!(
                (key.snapshotter.as_str(), key.key.as_str()),
                ("overlayfs", "rootfs")
            );
            match attempt {
                2 => send_grpc_error(&mut conn, snapshot.stream_id, 14, "snapshot busy"),
                3 => send_unary_ok(&mut conn, snapshot.stream_id, &Empty {}).unwrap(),
                _ => send_grpc_error(&mut conn, snapshot.stream_id, 5, "already removed"),
            }
        }
        if attempt == 4 {
            let stat = next_rpc(&mut conn, "snapshots.v1.Snapshots/Stat");
            send_grpc_error(&mut conn, stat.stream_id, 5, "gone");
            let remove = next_rpc(&mut conn, "containers.v1.Containers/Delete");
            send_unary_ok(&mut conn, remove.stream_id, &Empty {}).unwrap();
        }
        finish_conn(conn);
    }
}

#[test]
fn cleanup_keeps_ownership_metadata_until_the_snapshot_and_log_are_gone() {
    let dir = TestDir::new();
    let socket = dir.path().join("server.sock");
    let log = dir.path().join("task.log");
    fs::create_dir(&log).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || serve_cleanup(&listener));
    let client = Client::connect(&socket, "pumpkin").unwrap();
    let remove = || {
        client.remove_checked("box", |labels| {
            if labels["owner"] != "ours" {
                return Err("different run".into());
            }
            Ok(Some(log.clone()))
        })
    };
    assert!(remove().unwrap_err().contains("different run"));
    assert!(remove().unwrap_err().contains("shim shutdown failed"));
    assert!(remove().unwrap_err().contains("snapshot busy"));
    assert!(remove().unwrap_err().contains("task.log"));
    fs::remove_dir(&log).unwrap();
    fs::write(&log, b"stderr").unwrap();
    remove().unwrap();
    assert!(!log.exists());
    server.join().unwrap();
}

#[test]
fn absent_metadata_never_authorizes_an_unlabeled_snapshot() {
    use containerd::proto::SnapshotKey;
    let dir = TestDir::new();
    let socket = dir.path().join("server.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        serve_version_conn(&listener, "v2.0.0");
        for code in [0, 14, 5] {
            let mut conn = accept_h2(&listener);
            let get = next_rpc(&mut conn, "containers.v1.Containers/Get");
            send_grpc_error(&mut conn, get.stream_id, 5, "no container");
            let list = next_rpc(&mut conn, "leases.v1.Leases/List");
            send_unary_ok(
                &mut conn,
                list.stream_id,
                &containerd::proto::ListLeasesResponse::default(),
            )
            .unwrap();
            let stat = next_rpc(&mut conn, "snapshots.v1.Snapshots/Stat");
            let key = SnapshotKey::decode(stat.body.as_slice()).unwrap();
            assert_eq!(
                (key.snapshotter.as_str(), key.key.as_str()),
                ("overlayfs", "box")
            );
            if code == 0 {
                send_unary_ok(&mut conn, stat.stream_id, &Empty {}).unwrap();
            } else {
                send_grpc_error(&mut conn, stat.stream_id, code, "snapshot status");
            }
            if code == 5 {
                let check = next_rpc(&mut conn, "containers.v1.Containers/Get");
                send_grpc_error(&mut conn, check.stream_id, 5, "no container");
            }
            finish_conn(conn);
        }
    });
    let client = Client::connect(&socket, "pumpkin").unwrap();
    let remove = || client.remove_checked("box", |_| panic!("no owner metadata"));
    assert!(remove().unwrap_err().contains("without container metadata"));
    assert!(remove().unwrap_err().contains("checking for snapshot"));
    remove().unwrap();
    server.join().unwrap();
}

fn owned(labels: &BTreeMap<String, String>) -> Result<Option<PathBuf>, String> {
    if labels
        .get("pumpkin.run")
        .is_some_and(|value| value == "ours")
    {
        Ok(None)
    } else {
        Err("different owner".into())
    }
}

fn assert_daemon_clean(daemon: &containerd::simulation::Daemon) {
    let live = daemon.inventory();
    assert!(live.leases.is_empty() && live.pins.is_empty());
    assert!(live.snapshots.is_empty() && live.containers.is_empty());
    assert!(live.tasks.is_empty() && live.logs.is_empty());
}

fn create<'a>(
    wire: containerd::simulation::Wire<'a>,
    config: &RunConfig,
) -> Result<containerd::operation::Operation<containerd::simulation::Wire<'a>>, String> {
    containerd::operation::Operation::create(
        wire,
        containerd::DEFAULT_NAMESPACE,
        config,
        "pumpkin.run",
        jiff::Timestamp::UNIX_EPOCH,
        config.timeout,
    )
}

#[test]
fn label_bytes_are_bounded_before_the_first_lease() {
    use containerd::simulation::Daemon;

    let daemon = Daemon::new(std::num::NonZeroUsize::MIN);
    let mut config = tracked_config();
    let value = format!("/{}", "é".repeat(2042));
    config.labels.insert("pumpkin.log".into(), value.clone());
    assert!(create(daemon.wire(), &config).is_ok());
    config.labels.insert("pumpkin.log".into(), value + "x");
    let error = create(daemon.wire(), &config).err().unwrap();
    assert!(error.contains("4097-byte label"), "{error}");
    assert!(daemon.inventory().reached.is_empty());
    assert_daemon_clean(&daemon);
}

fn tracked_config() -> RunConfig {
    let mut config = sample_run_config("ours.box");
    config.labels.insert("pumpkin.run".into(), "ours".into());
    config
        .labels
        .insert("log".into(), config.log_path.as_str().to_owned());
    config
}

#[test]
fn cancelling_a_task_create_before_and_after_its_rejection() {
    use containerd::Creation;
    use containerd::operation::Step;
    use containerd::simulation::{Daemon, Fault, Rpc};
    use stdx::reactor::Interest;

    let config = tracked_config();
    for received in [false, true] {
        let daemon = Daemon::new(std::num::NonZeroUsize::MIN);
        daemon.fault.set(Some(Fault::RejectTask));
        let wire = daemon.wire();
        let ready = wire.readiness();
        let mut create = create(wire, &config).unwrap();
        let mut saved = Creation::NotStarted;
        let mut cancelled = false;
        let why = loop {
            match create.step(daemon.clock.now()) {
                Step::Again => continue,
                Step::Checkpoint(at) => saved = at,
                Step::Wait(interest, _) => {
                    if daemon.fault.get().is_some() || received && interest == Interest::Read {
                        assert!(ready.ready(interest));
                        continue;
                    }
                }
                Step::Done(result) => break result.unwrap_err(),
                Step::Check(_) | Step::Unlink(_) => panic!("unexpected removal during create"),
            }
            // Stop at the first wait after dispatch, or let the rejection arrive
            // and stop before the next write to the daemon.
            if daemon.fault.get().is_none() {
                create.cancel(daemon.clock.now());
                cancelled = true;
            }
        };
        assert!(cancelled);
        {
            let live = daemon.inventory();
            assert_eq!(live.reached[&Rpc::CreateTask], 1);
            assert!(!live.reached.contains_key(&Rpc::UpdateContainer));
            assert!(live.tasks.is_empty());
        }
        daemon
            .confirm(&config.id, saved, "pumpkin.run", "ours")
            .unwrap();
        if received {
            assert!(why.contains("Unknown"), "{why}");
            assert_eq!(saved, Creation::Container);
            remove_on_readiness(&daemon, &config);
        } else {
            assert_eq!(saved, Creation::Task);
            assert!(daemon.remove(&config.id, owned).is_err());
            assert!(daemon.inventory().containers.contains_key(&config.id));
            assert!(daemon.inventory().snapshots.contains_key(&config.id));
            assert_eq!(daemon.inventory().logs.len(), 1);
        }
    }
}

#[test]
fn the_owner_controls_progress_and_deadlines_on_a_fragmented_connection() {
    use std::num::NonZeroUsize;

    use containerd::Creation::{Container, Lease, Task};
    use containerd::operation::Step;
    use containerd::simulation::{Daemon, Fault, Rpc};
    use stdx::reactor::Interest;

    enum Case {
        Complete,
        Expire,
        Cancel,
        LostReply,
    }

    let config = tracked_config();
    for case in [Case::Complete, Case::Expire, Case::Cancel, Case::LostReply] {
        let stop = matches!(case, Case::Expire | Case::Cancel);
        let daemon = Daemon::new(NonZeroUsize::MIN);
        if matches!(case, Case::LostReply) {
            daemon.fault.set(Some(Fault::After(Rpc::CreateTask)));
        }
        let wire = daemon.wire();
        let ready = wire.readiness();
        assert!(!ready.ready(Interest::Read));
        let mut create = create(wire, &config).unwrap();
        let mut checkpoints = Vec::new();
        let mut partial = false;
        let result = loop {
            match create.step(daemon.clock.now()) {
                Step::Again => {}
                Step::Checkpoint(at) => checkpoints.push(at),
                Step::Wait(interest, until) => {
                    assert_eq!(until, config.timeout);
                    if stop && checkpoints.last() == Some(&Task) && interest == Interest::Write {
                        // Stop after sending just one byte of Tasks/Create.
                        if partial {
                            if matches!(case, Case::Cancel) {
                                create.cancel(daemon.clock.now());
                            } else {
                                daemon.clock.elapse(until);
                            }
                            continue;
                        }
                        partial = true;
                    }
                    assert!(ready.ready(interest));
                }
                Step::Done(result) => break result,
                Step::Check(_) | Step::Unlink(_) => panic!("unexpected removal during create"),
            }
        };
        assert_eq!(daemon.fault.get(), None);
        assert_eq!(result.is_ok(), matches!(case, Case::Complete), "{result:?}");
        assert_eq!(daemon.inventory().tasks.contains_key(&config.id), !stop);
        if matches!(case, Case::Expire) {
            assert_eq!(daemon.clock.now(), config.timeout);
        } else {
            assert_eq!(daemon.clock.now(), Duration::ZERO);
        }
        if stop {
            assert_eq!(checkpoints, [Lease, Container, Task, Container]);
            assert!(!daemon.inventory().reached.contains_key(&Rpc::CreateTask));
            daemon
                .confirm(&config.id, Container, "pumpkin.run", "ours")
                .unwrap();
        } else {
            assert_eq!(checkpoints, [Lease, Container, Task]);
        }
        remove_on_readiness(&daemon, &config);
    }
}

fn remove_on_readiness(daemon: &containerd::simulation::Daemon, config: &RunConfig) {
    use containerd::operation::{Operation, Step};

    let now = daemon.clock.now();
    let wire = daemon.wire();
    let ready = wire.readiness();
    let mut remove = Operation::remove(wire, containerd::DEFAULT_NAMESPACE, &config.id, now);
    loop {
        match remove.step(now) {
            Step::Again => {}
            Step::Wait(interest, _) => assert!(ready.ready(interest)),
            Step::Checkpoint(_) => panic!("unexpected creation during remove"),
            Step::Check(labels) => {
                let result = owned(labels).map(|_| labels.get("log").map(PathBuf::from));
                remove.checked(result);
            }
            Step::Unlink(path) => {
                assert_eq!(path, Path::new(config.log_path.as_str()));
                assert!(daemon.inventory().tasks.is_empty());
                let result = daemon.unlink(path);
                remove.unlinked(result);
            }
            Step::Done(result) => break result.unwrap(),
        }
    }
    assert_eq!(daemon.clock.now(), now);
    assert_daemon_clean(daemon);
}

#[test]
fn confirming_a_create_checks_the_resource_and_both_labels_without_deleting() {
    use containerd::Creation;
    use containerd::proto::{Container, GetContainerResponse, ListLeasesResponse};

    let dir = TestDir::new();
    let socket = dir.path().join("server.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let cases = [
        ("other", "ours", "box", false),
        ("box", "other", "box", false),
        ("box", "ours", "other", false),
        ("box", "ours", "box", true),
    ];
    let server = thread::spawn(move || {
        serve_version_conn(&listener, "v2.0.0");
        for (id, run, key, _) in cases {
            let labels = BTreeMap::from([
                ("pumpkin.run".into(), run.into()),
                ("pumpkin.container".into(), key.into()),
            ]);
            let mut conn = accept_h2(&listener);
            let list = next_rpc(&mut conn, "leases.v1.Leases/List");
            let lease = Lease {
                id: id.into(),
                labels: labels.clone(),
            };
            send_unary_ok(
                &mut conn,
                list.stream_id,
                &ListLeasesResponse {
                    leases: vec![lease],
                },
            )
            .unwrap();
            assert!(read_captured_unary(&mut conn).is_err());
            let mut conn = accept_h2(&listener);
            let get = next_rpc(&mut conn, "containers.v1.Containers/Get");
            let container = Container {
                id: id.into(),
                labels,
                ..Container::default()
            };
            send_unary_ok(
                &mut conn,
                get.stream_id,
                &GetContainerResponse {
                    container: Some(container),
                },
            )
            .unwrap();
            assert!(read_captured_unary(&mut conn).is_err());
        }
    });
    let client = Client::connect(&socket, "pumpkin").unwrap();
    for (_, _, _, matched) in cases {
        for creation in [Creation::Lease, Creation::Container] {
            let result = client.confirm("box", creation, "pumpkin.run", "ours");
            assert_eq!(result.is_ok(), matched, "{creation:?}: {result:?}");
        }
    }
    server.join().unwrap();
}

#[test]
fn only_the_exact_owned_active_rootfs_can_be_removed_without_a_container() {
    use containerd::proto::{ListLeasesResponse, SnapshotInfo, StatSnapshotResponse};
    let dir = TestDir::new();
    let socket = dir.path().join("server.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let cases = [
        ("box", 2, "other", "box"),
        ("box", 2, "ours", "different"),
        ("elsewhere", 2, "ours", "box"),
        ("box", 3, "ours", "box"),
    ];
    let server = thread::spawn(move || {
        serve_version_conn(&listener, "v2.0.0");
        for (name, kind, run, owner) in cases {
            let mut conn = accept_h2(&listener);
            let get = next_rpc(&mut conn, "containers.v1.Containers/Get");
            send_grpc_error(&mut conn, get.stream_id, 5, "missing container");
            let list = next_rpc(&mut conn, "leases.v1.Leases/List");
            send_unary_ok(&mut conn, list.stream_id, &ListLeasesResponse::default()).unwrap();
            let stat = next_rpc(&mut conn, "snapshots.v1.Snapshots/Stat");
            let labels = BTreeMap::from([
                ("pumpkin.run".into(), run.into()),
                ("pumpkin.container".into(), owner.into()),
            ]);
            send_unary_ok(
                &mut conn,
                stat.stream_id,
                &StatSnapshotResponse {
                    info: Some(SnapshotInfo {
                        name: name.into(),
                        kind,
                        labels,
                    }),
                },
            )
            .unwrap();
            assert!(read_captured_unary(&mut conn).is_err());
        }
    });
    let client = Client::connect(&socket, "pumpkin").unwrap();
    for _ in cases {
        assert!(client.remove_checked("box", owned).is_err());
    }
    server.join().unwrap();
}

#[test]
fn a_missing_task_cannot_close_a_pending_create() {
    use containerd::proto::{
        Container, GetContainerResponse, GetTaskResponse, Process, UpdateContainerRequest,
    };
    let dir = TestDir::new();
    let socket = dir.path().join("server.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        serve_version_conn(&listener, "v2.0.0");
        let container = Container {
            id: "box".into(),
            snapshotter: "overlayfs".into(),
            snapshot_key: "box".into(),
            labels: BTreeMap::from([
                ("pumpkin.run".into(), "ours".into()),
                ("pumpkin.container".into(), "box".into()),
                ("pumpkin.task.pending".into(), "box".into()),
            ]),
            ..Container::default()
        };
        let response = GetContainerResponse {
            container: Some(container),
        };
        let created = |id: &str| GetTaskResponse {
            process: Some(Process {
                id: id.into(),
                status: 1,
                ..Process::default()
            }),
        };
        for status in [
            None,
            Some(GetTaskResponse::default()),
            Some(created("other")),
            Some(created("box")),
        ] {
            let mut conn = accept_h2(&listener);
            let get = next_rpc(&mut conn, "containers.v1.Containers/Get");
            send_unary_ok(&mut conn, get.stream_id, &response).unwrap();
            let get = next_rpc(&mut conn, "tasks.v1.Tasks/Get");
            match status {
                None => send_grpc_error(&mut conn, get.stream_id, 5, "not yet registered"),
                Some(ref process) => send_unary_ok(&mut conn, get.stream_id, process).unwrap(),
            }
            if status == Some(created("box")) {
                let update = next_rpc(&mut conn, "containers.v1.Containers/Update");
                let request = UpdateContainerRequest::decode(update.body.as_slice()).unwrap();
                assert_eq!(
                    request.update_mask.unwrap().paths,
                    ["labels.pumpkin.task.pending"]
                );
                assert_eq!(
                    request.container.unwrap().labels,
                    BTreeMap::from([("pumpkin.task.pending".into(), String::new())])
                );
                send_unary_ok(&mut conn, update.stream_id, &Empty {}).unwrap();
                let delete = next_rpc(&mut conn, "tasks.v1.Tasks/Delete");
                send_grpc_error(&mut conn, delete.stream_id, 14, "still running");
            }
            assert!(read_captured_unary(&mut conn).is_err());
        }
    });
    let client = Client::connect(&socket, "pumpkin").unwrap();
    let remove = || client.remove_checked("box", owned).unwrap_err();
    assert!(remove().contains("may still be starting"));
    assert!(remove().contains("without the requested task"));
    assert!(remove().contains("without the requested task"));
    assert!(remove().contains("still running"));
    server.join().unwrap();
}

fn next_rpc(conn: &mut UnixStream, method: &str) -> CapturedUnary {
    let request = read_captured_unary(conn).unwrap();
    assert_eq!(
        request.path.strip_prefix("/containerd.services."),
        Some(method)
    );
    assert_eq!(request.lease, None);
    request
}

fn serve_version_conn(listener: &UnixListener, version: &str) {
    let mut conn = accept_h2(listener);
    let stream_id = read_unary_request(&mut conn).unwrap();
    send_unary_ok(
        &mut conn,
        stream_id,
        &VersionResponse {
            version: version.to_owned(),
            revision: "rev".to_owned(),
        },
    )
    .unwrap();
    finish_conn(conn);
}

fn encode_hpack_len(out: &mut Vec<u8>, huffman: bool, len: usize) {
    let mask = if huffman { 0x80 } else { 0x00 };
    if len < 127 {
        out.push(mask | u8::try_from(len).unwrap());
    } else {
        out.push(mask | 127);
        let mut rem = len - 127;
        while rem >= 128 {
            out.push(u8::try_from(rem & 0x7f).unwrap() | 0x80);
            rem >>= 7;
        }
        out.push(u8::try_from(rem).unwrap());
    }
}

fn encode_plain_hpack_field(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(0x00);
    encode_hpack_len(out, false, name.len());
    out.extend_from_slice(name.as_bytes());
    encode_hpack_len(out, false, value.len());
    out.extend_from_slice(value.as_bytes());
}

fn ok_response_headers() -> Vec<u8> {
    let mut out = vec![0x88]; // :status: 200
    encode_plain_hpack_field(&mut out, "content-type", "application/grpc");
    out
}

fn grpc_trailers(code: u32, message: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_plain_hpack_field(&mut out, "grpc-status", &code.to_string());
    if let Some(msg) = message {
        encode_plain_hpack_field(&mut out, "grpc-message", msg);
    }
    out
}

fn grpc_frame<M: prost::Message>(msg: &M) -> Vec<u8> {
    let encoded = msg.encode_to_vec();
    let mut out = Vec::with_capacity(5 + encoded.len());
    out.push(0);
    out.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&encoded);
    out
}

fn decode_hpack_int(buf: &[u8], pos: &mut usize, prefix_bits: u8) -> usize {
    let max = (1_usize << prefix_bits) - 1;
    let mut val = usize::from(buf[*pos]) & max;
    *pos += 1;
    if val < max {
        return val;
    }
    let mut shift = 0_u32;
    loop {
        let b = buf[*pos];
        *pos += 1;
        val += usize::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return val;
        }
        shift += 7;
    }
}

fn decode_plain_str(buf: &[u8], pos: &mut usize) -> String {
    assert_eq!(buf[*pos] & 0x80, 0);
    let len = decode_hpack_int(buf, pos, 7);
    let text = String::from_utf8(buf[*pos..*pos + len].to_vec()).unwrap();
    *pos += len;
    text
}

fn decode_client_headers(block: &[u8]) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let mut pos = 0;
    while pos < block.len() {
        let first = block[pos];
        if first == 0x83 {
            headers.push((":method".to_owned(), "POST".to_owned()));
            pos += 1;
        } else if first == 0x86 {
            headers.push((":scheme".to_owned(), "http".to_owned()));
            pos += 1;
        } else {
            let idx = decode_hpack_int(block, &mut pos, 4);
            let name = match idx {
                0 => decode_plain_str(block, &mut pos),
                1 => ":authority".to_owned(),
                4 => ":path".to_owned(),
                31 => "content-type".to_owned(),
                other => panic!("unexpected static name index {other}"),
            };
            let value = decode_plain_str(block, &mut pos);
            headers.push((name, value));
        }
    }
    headers
}

fn read_unary_request(stream: &mut UnixStream) -> io::Result<u32> {
    let mut stream_id = 0;
    let mut header_block = Vec::new();
    loop {
        let frame = read_frame(stream)?;
        match frame.frame_type {
            FRAME_SETTINGS | FRAME_WINDOW_UPDATE | FRAME_PING => {}
            FRAME_HEADERS => {
                stream_id = frame.stream_id;
                header_block.extend_from_slice(&frame.payload);
                if frame.flags & FLAG_END_STREAM != 0 {
                    break;
                }
            }
            FRAME_DATA => {
                assert_eq!(frame.stream_id, stream_id);
                if frame.flags & FLAG_END_STREAM != 0 {
                    break;
                }
            }
            other => panic!("unexpected client frame type {other}"),
        }
    }
    let _ = decode_client_headers(&header_block);
    Ok(stream_id)
}

fn send_unary_ok<M: prost::Message>(
    stream: &mut UnixStream,
    stream_id: u32,
    msg: &M,
) -> io::Result<()> {
    write_frame(
        stream,
        FRAME_HEADERS,
        FLAG_END_HEADERS,
        stream_id,
        &ok_response_headers(),
    )?;
    write_frame(stream, FRAME_DATA, 0, stream_id, &grpc_frame(msg))?;
    write_frame(
        stream,
        FRAME_HEADERS,
        FLAG_END_HEADERS | FLAG_END_STREAM,
        stream_id,
        &grpc_trailers(0, None),
    )
}

fn send_trailers_only(conn: &mut UnixStream, stream_id: u32, block: &[u8]) {
    write_frame(
        conn,
        FRAME_HEADERS,
        FLAG_END_HEADERS | FLAG_END_STREAM,
        stream_id,
        block,
    )
    .unwrap();
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn build_hpack_status_block(msg_huffman_hex: &str) -> Vec<u8> {
    let mut out = vec![0x88];
    encode_plain_hpack_field(&mut out, "grpc-status", "2");
    out.push(0x00);
    encode_hpack_len(&mut out, false, "grpc-message".len());
    out.extend_from_slice(b"grpc-message");
    let raw = hex_bytes(msg_huffman_hex);
    encode_hpack_len(&mut out, true, raw.len());
    out.extend_from_slice(&raw);
    out
}

#[test]
fn grpc_timeout_formats_within_eight_digits_and_unit() {
    assert_eq!(format_grpc_timeout(Duration::from_micros(500)), "500u");
    assert_eq!(format_grpc_timeout(Duration::ZERO), "1u");
    assert_eq!(format_grpc_timeout(Duration::from_millis(1_500)), "1500m");
    assert_eq!(format_grpc_timeout(Duration::from_hours(48)), "172800S");
    assert_eq!(format_grpc_timeout(Duration::MAX), "99999999H");
}

fn serve_hpack_cases(listener: &UnixListener) {
    serve_version_conn(listener, "v2.0.0");

    // Conn 2: "www.example.com" Huffman vector
    // (https://www.rfc-editor.org/rfc/rfc7541.html#appendix-C.4.1).
    let mut c = accept_h2(listener);
    let sid = read_unary_request(&mut c).unwrap();
    send_trailers_only(
        &mut c,
        sid,
        &build_hpack_status_block("f1e3c2e5f23a6ba0ab90f4ff"),
    );
    finish_conn(c);

    // Conn 3: Dynamic table insert across 3 sequential RPCs in one `get_image` session.
    let (manifest_bytes, _) = sample_manifest_and_config(8);
    let mut c = accept_h2(listener);
    let sid1 = read_unary_request(&mut c).unwrap();
    let mut hdrs = ok_response_headers();
    hdrs.push(0x40);
    let k = hex_bytes("25a849e95ba97d7f");
    let v = hex_bytes("25a849e95bb8e8b4bf");
    encode_hpack_len(&mut hdrs, true, k.len());
    hdrs.extend_from_slice(&k);
    encode_hpack_len(&mut hdrs, true, v.len());
    hdrs.extend_from_slice(&v);
    write_frame(&mut c, FRAME_HEADERS, FLAG_END_HEADERS, sid1, &hdrs).unwrap();
    let img_resp = GetImageResponse {
        image: Some(Image {
            name: "dyn".to_owned(),
            labels: BTreeMap::new(),
            target: Some(Descriptor {
                media_type: MANIFEST_MEDIA_TYPES[0].to_owned(),
                digest: "sha256:man".to_owned(),
                size: i64::try_from(manifest_bytes.len()).unwrap(),
                annotations: BTreeMap::new(),
            }),
            created_at: None,
            updated_at: None,
        }),
    };
    write_frame(&mut c, FRAME_DATA, 0, sid1, &grpc_frame(&img_resp)).unwrap();
    send_trailers_only(&mut c, sid1, &grpc_trailers(0, None));

    // RPC 2 on same session references dynamic index 62 and streams manifest bytes.
    let sid2 = read_unary_request(&mut c).unwrap();
    let mut hdrs2 = vec![0x88, 0x80 | 0x3e];
    encode_plain_hpack_field(&mut hdrs2, "content-type", "application/grpc");
    write_frame(&mut c, FRAME_HEADERS, FLAG_END_HEADERS, sid2, &hdrs2).unwrap();
    let chunk = ReadContentResponse {
        offset: 0,
        data: manifest_bytes,
    };
    write_frame(&mut c, FRAME_DATA, 0, sid2, &grpc_frame(&chunk)).unwrap();
    send_trailers_only(&mut c, sid2, &grpc_trailers(0, None));

    // RPC 3 evicts dynamic table to 0 (0x20) then references index 62 -> out of range.
    let sid3 = read_unary_request(&mut c).unwrap();
    send_trailers_only(&mut c, sid3, &[0x20, 0x88, 0x80 | 0x3e]);
    finish_conn(c);

    // Conns 4..=7: "no-cache" Huffman vector
    // (https://www.rfc-editor.org/rfc/rfc7541.html#appendix-C.4.2) + 3 invalid padding cases.
    for hex in ["a8eb10649cbf", "f1e3c2e5f23a6ba0ab90f4fe", "ff", "ffffffff"] {
        let mut c = accept_h2(listener);
        let sid = read_unary_request(&mut c).unwrap();
        send_trailers_only(&mut c, sid, &build_hpack_status_block(hex));
        finish_conn(c);
    }
}

#[test]
fn hpack_rfc7541_vectors_and_huffman_edge_cases() {
    let dir = TestDir::new();
    let socket = dir.path().join("hpack.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || serve_hpack_cases(&listener));

    let client = Client::connect(&socket, "ns-hpack").unwrap();
    assert_eq!(client.version().version, "v2.0.0");

    assert!(
        client
            .get_image("a")
            .unwrap_err()
            .contains("www.example.com")
    );
    assert!(
        client
            .get_image("dyn")
            .unwrap_err()
            .contains("out of range")
    );
    assert!(client.get_image("b").unwrap_err().contains("no-cache"));
    assert!(client.get_image("d").unwrap_err().contains("EOS prefix"));
    assert!(
        client
            .get_image("e")
            .unwrap_err()
            .contains("overlong padding")
    );
    assert!(client.get_image("f").unwrap_err().contains("EOS"));

    server.join().unwrap();
}

fn serve_unary_ping_and_version(listener: &UnixListener) {
    let mut c1 = accept_h2(listener);
    let ping_data = *b"PUMPKIN!";
    write_frame(&mut c1, FRAME_PING, 0, 0, &ping_data).unwrap();
    let mut saw_settings_ack = false;
    let mut saw_ping_ack = false;
    let mut stream_id = 0;
    let mut header_block = Vec::new();
    loop {
        let frame = read_frame(&mut c1).unwrap();
        match frame.frame_type {
            FRAME_SETTINGS if frame.flags & FLAG_ACK != 0 => saw_settings_ack = true,
            FRAME_PING if frame.flags & FLAG_ACK != 0 => {
                assert_eq!(frame.payload.as_slice(), ping_data.as_slice());
                saw_ping_ack = true;
            }
            FRAME_HEADERS => {
                stream_id = frame.stream_id;
                header_block.extend_from_slice(&frame.payload);
                if frame.flags & FLAG_END_STREAM != 0 {
                    break;
                }
            }
            FRAME_DATA if frame.flags & FLAG_END_STREAM != 0 => break,
            FRAME_WINDOW_UPDATE | FRAME_SETTINGS | FRAME_PING | FRAME_DATA => {}
            other => panic!("unexpected frame {other}"),
        }
    }
    let headers = decode_client_headers(&header_block);
    assert!(headers.iter().any(|(k, v)| k == ":method" && v == "POST"));
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "containerd-namespace" && v == "test-ns")
    );
    assert!(headers.iter().any(|(k, _)| k == "grpc-timeout"));
    send_unary_ok(
        &mut c1,
        stream_id,
        &VersionResponse {
            version: "v2.1.0".to_owned(),
            revision: "abc".to_owned(),
        },
    )
    .unwrap();
    while !(saw_settings_ack && saw_ping_ack) {
        let frame = read_frame(&mut c1).unwrap();
        if frame.frame_type == FRAME_SETTINGS && frame.flags & FLAG_ACK != 0 {
            saw_settings_ack = true;
        } else if frame.frame_type == FRAME_PING && frame.flags & FLAG_ACK != 0 {
            assert_eq!(frame.payload.as_slice(), ping_data.as_slice());
            saw_ping_ack = true;
        }
    }
    finish_conn(c1);
}

fn serve_unary_protocol_features(listener: &UnixListener) {
    serve_unary_ping_and_version(listener);

    // Conn 2: HEADERS (PADDED + PRIORITY) + CONTINUATION + graceful GOAWAY(NO_ERROR).
    let mut c2 = accept_h2(listener);
    let sid2 = read_unary_request(&mut c2).unwrap();
    let mut graceful = Vec::new();
    graceful.extend_from_slice(&sid2.to_be_bytes());
    graceful.extend_from_slice(&0_u32.to_be_bytes());
    write_frame(&mut c2, FRAME_GOAWAY, 0, 0, &graceful).unwrap();
    let h1 = vec![2_u8, 0, 0, 0, 0, 16, 0x88, 0xaa, 0xbb];
    write_frame(
        &mut c2,
        FRAME_HEADERS,
        FLAG_PADDED | FLAG_PRIORITY,
        sid2,
        &h1,
    )
    .unwrap();
    let mut cont = Vec::new();
    encode_plain_hpack_field(&mut cont, "content-type", "application/grpc");
    write_frame(&mut c2, FRAME_CONTINUATION, FLAG_END_HEADERS, sid2, &cont).unwrap();
    write_frame(
        &mut c2,
        FRAME_DATA,
        0,
        sid2,
        &grpc_frame(&ListImagesResponse { images: Vec::new() }),
    )
    .unwrap();
    send_trailers_only(&mut c2, sid2, &grpc_trailers(0, None));
    finish_conn(c2);

    // Conn 3: Trailers-Only error with percent-encoded UTF-8 grpc-message.
    let mut c3 = accept_h2(listener);
    let sid3 = read_unary_request(&mut c3).unwrap();
    let mut trailers_only = vec![0x88];
    encode_plain_hpack_field(&mut trailers_only, "grpc-status", "7");
    encode_plain_hpack_field(
        &mut trailers_only,
        "grpc-message",
        "access%20denied%3A%20100%25%20%E2%9C%93",
    );
    send_trailers_only(&mut c3, sid3, &trailers_only);
    finish_conn(c3);

    serve_unary_error_conns(listener);
}

fn serve_unary_error_conns(listener: &UnixListener) {
    // Conn 4: HTTP 503 with a maximum-size DATA frame and no grpc-status -> Unavailable.
    let mut c4 = accept_h2(listener);
    let sid4 = read_unary_request(&mut c4).unwrap();
    let mut http503 = Vec::new();
    encode_plain_hpack_field(&mut http503, ":status", "503");
    encode_plain_hpack_field(&mut http503, "content-type", "text/plain");
    write_frame(&mut c4, FRAME_HEADERS, FLAG_END_HEADERS, sid4, &http503).unwrap();
    write_frame(
        &mut c4,
        FRAME_DATA,
        FLAG_END_STREAM,
        sid4,
        &vec![b'x'; 1 << 20],
    )
    .unwrap();
    finish_conn(c4);

    // Conn 5: HTTP 404 Trailers-Only -> Unimplemented.
    let mut c5 = accept_h2(listener);
    let sid5 = read_unary_request(&mut c5).unwrap();
    send_trailers_only(&mut c5, sid5, &[0x8d]); // static index 13 = :status: 404
    finish_conn(c5);

    // Conn 6: RST_STREAM(CANCEL = 8).
    let mut c6 = accept_h2(listener);
    let sid6 = read_unary_request(&mut c6).unwrap();
    write_frame(&mut c6, FRAME_RST_STREAM, 0, sid6, &8_u32.to_be_bytes()).unwrap();
    finish_conn(c6);

    // Conn 7: GOAWAY(ENHANCE_YOUR_CALM = 0xb, "draining").
    let mut c7 = accept_h2(listener);
    let _sid7 = read_unary_request(&mut c7).unwrap();
    let mut goaway = Vec::new();
    goaway.extend_from_slice(&0_u32.to_be_bytes());
    goaway.extend_from_slice(&0xb_u32.to_be_bytes());
    goaway.extend_from_slice(b"draining");
    write_frame(&mut c7, FRAME_GOAWAY, 0, 0, &goaway).unwrap();
    finish_conn(c7);
}

#[test]
fn unary_control_frames_continuation_errors_and_http_fallback() {
    let dir = TestDir::new();
    let socket = dir.path().join("unary.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || serve_unary_protocol_features(&listener));

    let client = Client::connect(&socket, "test-ns").unwrap();
    assert_eq!(client.version().version, "v2.1.0");
    assert_eq!(client.list_images().unwrap(), vec![]);

    let denied = client.delete_image("protected").unwrap_err();
    assert!(denied.contains("PermissionDenied"), "got: {denied}");
    assert!(
        denied.contains("access denied: 100% \u{2713}"),
        "got: {denied}"
    );

    let http503 = client.list_images().unwrap_err();
    assert!(http503.contains("Unavailable"), "got: {http503}");
    assert!(http503.contains("503"), "got: {http503}");

    let http404 = client.list_images().unwrap_err();
    assert!(http404.contains("Unimplemented"), "got: {http404}");
    assert!(http404.contains("404"), "got: {http404}");

    let rst = client.task_status("box-1").unwrap_err();
    assert!(rst.contains("CANCEL"), "got: {rst}");

    let goaway = client.task_status("box-2").unwrap_err();
    assert!(goaway.contains("GOAWAY"), "got: {goaway}");
    assert!(goaway.contains("ENHANCE_YOUR_CALM"), "got: {goaway}");
    assert!(goaway.contains("draining"), "got: {goaway}");

    server.join().unwrap();
}

fn sample_manifest_and_config(padding_bytes: usize) -> (Vec<u8>, Vec<u8>) {
    let manifest = serde_json::json!({
        "config": { "digest": "sha256:cfg", "size": 128 },
        "layers": [{ "digest": "sha256:layer1", "size": 1024 }]
    });
    let pad = "x".repeat(padding_bytes);
    let config = serde_json::json!({
        "os": "linux",
        "architecture": "amd64",
        "rootfs": { "diff_ids": ["sha256:diff1"] },
        "config": {
            "Env": ["A=1"],
            "WorkingDir": "/work",
            "Labels": { "pad": pad }
        }
    });
    (
        serde_json::to_vec(&manifest).unwrap(),
        serde_json::to_vec(&config).unwrap(),
    )
}

fn send_chunked_content(
    conn: &mut UnixStream,
    stream_id: u32,
    blob: &[u8],
    use_padding: bool,
) -> usize {
    write_frame(
        conn,
        FRAME_HEADERS,
        FLAG_END_HEADERS,
        stream_id,
        &ok_response_headers(),
    )
    .unwrap();
    let mut data_frames = 0;
    for (idx, chunk) in blob.chunks(4096).enumerate() {
        let msg = grpc_frame(&ReadContentResponse {
            offset: 0,
            data: chunk.to_vec(),
        });
        if use_padding && idx == 0 {
            let pad_len = 5_usize;
            let mut padded = Vec::with_capacity(1 + msg.len() + pad_len);
            padded.push(u8::try_from(pad_len).unwrap());
            padded.extend_from_slice(&msg);
            padded.extend_from_slice(&[0_u8; 5]);
            write_frame(conn, FRAME_DATA, FLAG_PADDED, stream_id, &padded).unwrap();
        } else {
            write_frame(conn, FRAME_DATA, 0, stream_id, &msg).unwrap();
        }
        data_frames += 1;
    }
    send_trailers_only(conn, stream_id, &grpc_trailers(0, None));
    data_frames
}

fn serve_streaming_and_timeout(
    listener: &UnixListener,
    manifest_bytes: &[u8],
    config_bytes: &[u8],
) -> (u64, u64, usize, usize) {
    serve_version_conn(listener, "v2.0.0");

    // Conn 2: Images/Get + Content/Read(manifest) + Content/Read(config) on one session.
    let mut c2 = accept_h2(listener);
    let sid = read_unary_request(&mut c2).unwrap();
    send_unary_ok(
        &mut c2,
        sid,
        &GetImageResponse {
            image: Some(Image {
                name: "example.invalid/big:v1".to_owned(),
                labels: BTreeMap::new(),
                target: Some(Descriptor {
                    media_type: MANIFEST_MEDIA_TYPES[0].to_owned(),
                    digest: "sha256:man".to_owned(),
                    size: i64::try_from(manifest_bytes.len()).unwrap(),
                    annotations: BTreeMap::new(),
                }),
                created_at: None,
                updated_at: None,
            }),
        },
    )
    .unwrap();

    let sid_m = read_unary_request(&mut c2).unwrap();
    let _ = send_chunked_content(&mut c2, sid_m, manifest_bytes, false);

    let sid_c = read_unary_request(&mut c2).unwrap();
    let data_frames = send_chunked_content(&mut c2, sid_c, config_bytes, true);

    let mut conn_inc = 0_u64;
    let mut stream_inc = 0_u64;
    let mut wu_frames = 0_usize;
    let _ = c2.set_read_timeout(Some(Duration::from_millis(500)));
    while let Ok(frame) = read_frame(&mut c2) {
        if frame.frame_type == FRAME_WINDOW_UPDATE && frame.payload.len() == 4 {
            let inc = u64::from(u32::from_be_bytes([
                frame.payload[0] & 0x7f,
                frame.payload[1],
                frame.payload[2],
                frame.payload[3],
            ]));
            wu_frames += 1;
            if frame.stream_id == 0 {
                conn_inc += inc;
            } else {
                stream_inc += inc;
            }
        }
    }

    // Conn 3: wait_task stalls after HEADERS so client times out.
    let mut c3 = accept_h2(listener);
    let sid_w = read_unary_request(&mut c3).unwrap();
    write_frame(
        &mut c3,
        FRAME_HEADERS,
        FLAG_END_HEADERS,
        sid_w,
        &ok_response_headers(),
    )
    .unwrap();
    let mut drain = [0_u8; 64];
    while matches!(c3.read(&mut drain), Ok(n) if n > 0) {}

    (conn_inc, stream_inc, wu_frames, data_frames)
}

#[test]
fn server_streaming_multiframe_window_update_and_deadline_timeout() {
    let dir = TestDir::new();
    let socket = dir.path().join("stream.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (manifest_bytes, config_bytes) = sample_manifest_and_config(72 * 1024);
    let server = thread::spawn(move || {
        serve_streaming_and_timeout(&listener, &manifest_bytes, &config_bytes)
    });

    let client = Client::connect(&socket, "ns-stream").unwrap();
    let info = client.get_image("example.invalid/big:v1").unwrap().unwrap();
    assert_eq!(info.working_dir.as_str(), "/work");
    assert_eq!(info.labels["pad"].len(), 72 * 1024);

    let began = Instant::now();
    let err = client
        .wait_task("stalled", Duration::from_millis(120))
        .unwrap_err();
    assert!(err.contains("DeadlineExceeded"), "got: {err}");
    assert!(began.elapsed() < Duration::from_secs(2));

    let (conn_inc, stream_inc, wu_frames, data_frames) = server.join().unwrap();
    assert!(
        conn_inc >= 64 * 1024,
        "conn WINDOW_UPDATE too small: {conn_inc}"
    );
    assert!(
        stream_inc >= 64 * 1024,
        "stream WINDOW_UPDATE too small: {stream_inc}"
    );
    assert!(
        wu_frames < data_frames,
        "expected batched WINDOW_UPDATE ({wu_frames} frames for {data_frames} DATA frames)"
    );
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct PullServerState {
    auth_streams: Mutex<BTreeMap<String, UnixStream>>,
    auth_opens: AtomicUsize,
    transfer_calls: AtomicUsize,
    manifest_bytes: Vec<u8>,
    config_bytes: Vec<u8>,
}

fn handle_pull_connection(mut conn: UnixStream, state: &Arc<PullServerState>) {
    if read_client_preface(&mut conn).is_err() {
        return;
    }
    loop {
        let Ok(frame) = read_frame(&mut conn) else {
            return;
        };
        if matches!(
            frame.frame_type,
            FRAME_SETTINGS | FRAME_WINDOW_UPDATE | FRAME_PING
        ) {
            continue;
        }
        assert_eq!(frame.frame_type, FRAME_HEADERS);
        let stream_id = frame.stream_id;
        let headers = decode_client_headers(&frame.payload);
        let path = headers
            .iter()
            .find(|(k, _)| k == ":path")
            .map(|(_, v)| v.as_str())
            .unwrap()
            .to_owned();

        if path == "/containerd.services.streaming.v1.Streaming/Stream" {
            handle_streaming_auth(conn, stream_id, state);
            return;
        }
        let body =
            read_remaining_unary_body(&mut conn, stream_id, frame.flags & FLAG_END_STREAM != 0);
        if dispatch_pull_unary(&mut conn, stream_id, &path, &body, state) {
            finish_conn(conn);
            return;
        }
    }
}

fn dispatch_pull_unary(
    conn: &mut UnixStream,
    stream_id: u32,
    path: &str,
    body: &[u8],
    state: &Arc<PullServerState>,
) -> bool {
    match path {
        "/containerd.services.version.v1.Version/Version" => {
            send_unary_ok(
                conn,
                stream_id,
                &VersionResponse {
                    version: "v2.0.0".to_owned(),
                    revision: "pull".to_owned(),
                },
            )
            .unwrap();
            true
        }
        "/containerd.services.transfer.v1.Transfer/Transfer" => {
            handle_transfer_call(conn, stream_id, body, state);
            true
        }
        "/containerd.services.images.v1.Images/Get" => {
            send_unary_ok(
                conn,
                stream_id,
                &GetImageResponse {
                    image: Some(Image {
                        name: "registry-1.docker.io/org/app:v1".to_owned(),
                        labels: BTreeMap::new(),
                        target: Some(Descriptor {
                            media_type: MANIFEST_MEDIA_TYPES[0].to_owned(),
                            digest: "sha256:man".to_owned(),
                            size: i64::try_from(state.manifest_bytes.len()).unwrap(),
                            annotations: BTreeMap::new(),
                        }),
                        created_at: None,
                        updated_at: None,
                    }),
                },
            )
            .unwrap();
            false
        }
        "/containerd.services.content.v1.Content/Read" => {
            let req = ReadContentRequest::decode(body).unwrap();
            let blob = if req.digest == "sha256:man" {
                &state.manifest_bytes
            } else {
                &state.config_bytes
            };
            send_chunked_content(conn, stream_id, blob, false);
            false
        }
        other => panic!("unexpected RPC path {other}"),
    }
}

fn read_remaining_unary_body(conn: &mut UnixStream, stream_id: u32, ended: bool) -> Vec<u8> {
    let mut body = Vec::new();
    if !ended {
        loop {
            let f = read_frame(conn).unwrap();
            if f.frame_type == FRAME_DATA && f.stream_id == stream_id {
                body.extend_from_slice(&f.payload);
                if f.flags & FLAG_END_STREAM != 0 {
                    break;
                }
            }
        }
    }
    if body.len() >= 5 {
        body[5..].to_vec()
    } else {
        Vec::new()
    }
}

fn make_auth_challenge(host: &str) -> Vec<u8> {
    grpc_frame(&Any::pack(
        TYPE_URL_AUTH_REQUEST,
        &AuthRequest {
            host: host.to_owned(),
            reference: "org/app:v1".to_owned(),
            wwwauthenticate: Vec::new(),
        },
    ))
}

fn handle_streaming_auth(mut conn: UnixStream, stream_id: u32, state: &Arc<PullServerState>) {
    let open_idx = state.auth_opens.fetch_add(1, Ordering::SeqCst);
    let init_frame = loop {
        let f = read_frame(&mut conn).unwrap();
        if f.frame_type == FRAME_DATA && f.stream_id == stream_id {
            break f;
        }
    };
    let any = Any::decode(&init_frame.payload[5..]).unwrap();
    assert_eq!(any.type_url, TYPE_URL_STREAM_INIT);
    let init = StreamInit::decode(any.value.as_slice()).unwrap();

    // The client can issue Transfer on the other socket as soon as it reads the ack.
    let auth = conn.try_clone().unwrap();
    state.auth_streams.lock().unwrap().insert(init.id, auth);

    // Auth open 1 coalesces HEADERS + StreamInit ack + two AuthRequests in one `write_all()`.
    if open_idx == 1 {
        let mut batch = Vec::new();
        append_frame(
            &mut batch,
            FRAME_HEADERS,
            FLAG_END_HEADERS,
            stream_id,
            &ok_response_headers(),
        );
        append_frame(
            &mut batch,
            FRAME_DATA,
            0,
            stream_id,
            &grpc_frame(&Any::default()),
        );
        let mut two_challenges = make_auth_challenge("registry-1.docker.io");
        two_challenges.extend_from_slice(&make_auth_challenge("ghcr.io"));
        append_frame(&mut batch, FRAME_DATA, 0, stream_id, &two_challenges);
        conn.write_all(&batch).unwrap();
    } else {
        write_frame(
            &mut conn,
            FRAME_HEADERS,
            FLAG_END_HEADERS,
            stream_id,
            &ok_response_headers(),
        )
        .unwrap();
        write_frame(
            &mut conn,
            FRAME_DATA,
            0,
            stream_id,
            &grpc_frame(&Any::default()),
        )
        .unwrap();
    }
}

fn read_auth_reply(auth_conn: &mut UnixStream) -> Option<AuthResponse> {
    let payload = loop {
        match read_frame(auth_conn) {
            Ok(f) if f.frame_type == FRAME_DATA && !f.payload.is_empty() => break f.payload,
            Ok(_) => {}
            Err(_) => return None,
        }
    };
    let any = Any::decode(&payload[5..]).unwrap();
    assert_eq!(any.type_url, TYPE_URL_AUTH_RESPONSE);
    Some(AuthResponse::decode(any.value.as_slice()).unwrap())
}

fn handle_transfer_call(
    conn: &mut UnixStream,
    stream_id: u32,
    body: &[u8],
    state: &Arc<PullServerState>,
) {
    let call_idx = state.transfer_calls.fetch_add(1, Ordering::SeqCst);
    let req = TransferRequest::decode(body).unwrap();
    let oci = OciRegistry::decode(req.source.unwrap().value.as_slice()).unwrap();
    let auth_id = oci.resolver.unwrap().auth_stream;

    if call_idx == 1 {
        let mut trailers_only = vec![0x88];
        encode_plain_hpack_field(&mut trailers_only, "grpc-status", "12");
        encode_plain_hpack_field(
            &mut trailers_only,
            "grpc-message",
            "unknown service Transfer",
        );
        send_trailers_only(conn, stream_id, &trailers_only);
        return;
    }

    let mut auth_conn = state.auth_streams.lock().unwrap().remove(&auth_id).unwrap();
    // Call 2 uses auth_open 1 where two AuthRequests were already coalesced with StreamInit ack.
    let expected_replies = if call_idx == 2 {
        2
    } else {
        let challenge = make_auth_challenge("registry-1.docker.io");
        write_frame(&mut auth_conn, FRAME_DATA, 0, 1, &challenge).unwrap();
        1
    };

    let mut ok = true;
    for _ in 0..expected_replies {
        let Some(resp) = read_auth_reply(&mut auth_conn) else {
            ok = false;
            break;
        };
        assert_eq!(resp.auth_type, AUTH_TYPE_CREDENTIALS);
        assert_eq!(resp.username, "robot");
        assert_eq!(resp.secret, "s3cr3t");
    }

    if ok {
        let _ = write_frame(
            &mut auth_conn,
            FRAME_HEADERS,
            FLAG_END_HEADERS | FLAG_END_STREAM,
            1,
            &grpc_trailers(0, None),
        );
        send_unary_ok(conn, stream_id, &Empty {}).unwrap();
    } else {
        let mut trailers_only = vec![0x88];
        encode_plain_hpack_field(&mut trailers_only, "grpc-status", "16");
        encode_plain_hpack_field(&mut trailers_only, "grpc-message", "auth stream closed");
        send_trailers_only(conn, stream_id, &trailers_only);
    }
}

fn run_pull_test_in_dir(base_dir: &Path) {
    let socket = base_dir.join("pull.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (manifest_bytes, config_bytes) = sample_manifest_and_config(64);
    let state = Arc::new(PullServerState {
        auth_streams: Mutex::new(BTreeMap::new()),
        auth_opens: AtomicUsize::new(0),
        transfer_calls: AtomicUsize::new(0),
        manifest_bytes,
        config_bytes,
    });
    let state_accept = Arc::clone(&state);
    let _accept = thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let st = Arc::clone(&state_accept);
            thread::spawn(move || handle_pull_connection(conn, &st));
        }
    });

    let client = Client::connect(&socket, "ns-pull").unwrap();
    let platform = Platform::linux_amd64();

    // 1. Authenticated two-socket poll(2) pull succeeds and verifies docker hub host mapping.
    let info = client
        .pull_image(
            "registry-1.docker.io/org/app:v1",
            &platform,
            Some(&PullAuth::CredentialHelper("testfake".to_owned())),
            false,
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(info.name, "registry-1.docker.io/org/app:v1");
    assert_eq!(info.diff_ids, vec!["sha256:diff1"]);
    let captured_host = fs::read_to_string(base_dir.join("captured-host.txt")).unwrap();
    assert_eq!(captured_host.trim(), "https://index.docker.io/v1/");

    // 2. Unimplemented Transfer service produces containerd >= 1.7 diagnostic.
    let unimpl = client
        .pull_image(
            "registry-1.docker.io/org/app:v1",
            &platform,
            None,
            true,
            Duration::from_secs(10),
        )
        .unwrap_err();
    assert!(unimpl.contains("1.7"), "got: {unimpl}");

    // 3. Coalesced StreamInit ack + two AuthRequests in one write_all() completes immediately.
    let coalesced = client
        .pull_image(
            "registry-1.docker.io/org/app:v1",
            &platform,
            Some(&PullAuth::CredentialHelper("testfake".to_owned())),
            false,
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(coalesced.name, "registry-1.docker.io/org/app:v1");
    let captured_last = fs::read_to_string(base_dir.join("captured-host.txt")).unwrap();
    assert_eq!(captured_last.trim(), "ghcr.io");

    // 4. Failing credential helper propagates helper error alongside Transfer failure.
    let cred_err = client
        .pull_image(
            "registry-1.docker.io/org/app:v1",
            &platform,
            Some(&PullAuth::CredentialHelper("testfail".to_owned())),
            false,
            Duration::from_secs(10),
        )
        .unwrap_err();
    assert!(cred_err.contains("credential error:"), "got: {cred_err}");
    assert!(cred_err.contains("no credentials found"), "got: {cred_err}");
}

#[test]
fn pull_image_two_socket_poll_with_auth_and_errors() {
    if let Some(dir) = std::env::var_os("PUMPKIN_TEST_PULL_DIR") {
        run_pull_test_in_dir(&PathBuf::from(dir));
        return;
    }

    let dir = TestDir::new();
    let captured = dir.path().join("captured-host.txt");
    write_executable(
        &dir.path().join("docker-credential-testfake"),
        &format!(
            "#!/bin/sh\ncat > '{}'\nprintf '{{\"Username\":\"robot\",\"Secret\":\"s3cr3t\"}}'\n",
            captured.display()
        ),
    );
    write_executable(
        &dir.path().join("docker-credential-testfail"),
        "#!/bin/sh\nprintf 'no credentials found\\n'\nexit 1\n",
    );

    let existing_path = std::env::var_os("PATH").unwrap_or_default();
    let joined_path = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&existing_path)),
    )
    .unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut cmd = process::command(&exe, Environment::Inherited);
    cmd.args([
        "--exact",
        "transport::pull_image_two_socket_poll_with_auth_and_errors",
        "--nocapture",
    ])
    .env("PATH", joined_path)
    .env("PUMPKIN_TEST_PULL_DIR", dir.path());
    let output = process::run(
        &mut cmd,
        Run::new(Bound::Within(Duration::from_secs(30)), Echo::Silent),
    );
    assert!(output.is_ok(), "subprocess failed: {output:?}");
}

#[test]
fn get_image_normalizes_and_validates_working_dir() {
    let cases = [
        ("", Some("/")),
        ("///", Some("/")),
        ("/app/", Some("/app")),
        ("/app//sub/./work/", Some("/app/sub/work")),
        ("relative/dir", None),
        ("/app/../etc", None),
    ];

    let dir = TestDir::new();
    let socket = dir.path().join("workdir.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let server_cases: Vec<String> = cases.iter().map(|&(wd, _)| wd.to_owned()).collect();
    let server = thread::spawn(move || {
        serve_version_conn(&listener, "v2.0.0");
        let manifest = serde_json::to_vec(&serde_json::json!({
            "config": { "digest": "sha256:cfg", "size": 64 },
            "layers": [{ "digest": "sha256:layer1", "size": 1024 }]
        }))
        .unwrap();
        for wd in server_cases {
            let config = serde_json::to_vec(&serde_json::json!({
                "os": "linux",
                "architecture": "amd64",
                "rootfs": { "diff_ids": ["sha256:diff1"] },
                "config": { "WorkingDir": wd }
            }))
            .unwrap();
            let mut conn = accept_h2(&listener);
            let sid = read_unary_request(&mut conn).unwrap();
            send_unary_ok(
                &mut conn,
                sid,
                &GetImageResponse {
                    image: Some(Image {
                        name: "example.invalid/wd:v1".to_owned(),
                        labels: BTreeMap::new(),
                        target: Some(Descriptor {
                            media_type: MANIFEST_MEDIA_TYPES[0].to_owned(),
                            digest: "sha256:man".to_owned(),
                            size: i64::try_from(manifest.len()).unwrap(),
                            annotations: BTreeMap::new(),
                        }),
                        created_at: None,
                        updated_at: None,
                    }),
                },
            )
            .unwrap();
            let sid_m = read_unary_request(&mut conn).unwrap();
            let _ = send_chunked_content(&mut conn, sid_m, &manifest, false);
            let sid_c = read_unary_request(&mut conn).unwrap();
            let _ = send_chunked_content(&mut conn, sid_c, &config, false);
        }
    });

    let client = Client::connect(&socket, "ns-wd").unwrap();
    for (raw, expected) in cases {
        let got = client.get_image("example.invalid/wd:v1");
        if let Some(norm) = expected {
            let info = got.unwrap().unwrap();
            assert_eq!(info.working_dir.as_str(), norm, "for raw `{raw}`");
        } else {
            let err = got.unwrap_err();
            assert!(err.contains("WorkingDir"), "for raw `{raw}`, got: {err}");
        }
    }
    server.join().unwrap();
}

struct CapturedUnary {
    stream_id: u32,
    path: String,
    lease: Option<String>,
    body: Vec<u8>,
}

fn read_captured_unary(stream: &mut UnixStream) -> io::Result<CapturedUnary> {
    let (stream_id, header_block, ended) = loop {
        let frame = read_frame(stream)?;
        match frame.frame_type {
            FRAME_SETTINGS | FRAME_WINDOW_UPDATE | FRAME_PING => {}
            FRAME_HEADERS => {
                break (
                    frame.stream_id,
                    frame.payload,
                    frame.flags & FLAG_END_STREAM != 0,
                );
            }
            other => panic!("unexpected client frame type {other}"),
        }
    };
    let headers = decode_client_headers(&header_block);
    let path = headers
        .iter()
        .find(|(k, _)| k == ":path")
        .map(|(_, v)| v.clone())
        .unwrap();
    let lease = headers
        .iter()
        .find(|(k, _)| k == "containerd-lease")
        .map(|(_, v)| v.clone());
    let body = read_remaining_unary_body(stream, stream_id, ended);
    Ok(CapturedUnary {
        stream_id,
        path,
        lease,
        body,
    })
}

fn send_grpc_error(conn: &mut UnixStream, stream_id: u32, code: u32, message: &str) {
    let mut trailers = vec![0x88];
    encode_plain_hpack_field(&mut trailers, "grpc-status", &code.to_string());
    encode_plain_hpack_field(&mut trailers, "grpc-message", message);
    send_trailers_only(conn, stream_id, &trailers);
}

fn assert_lease_create_req(req: &CapturedUnary) {
    assert_eq!(req.path, "/containerd.services.leases.v1.Leases/Create");
    assert_eq!(req.lease, None);
    let parsed = CreateLeaseRequest::decode(req.body.as_slice()).unwrap();
    assert_eq!(parsed.id, "");
    let expire = &parsed.labels["containerd.io/gc.expire"];
    assert_eq!(
        expire.len(),
        20,
        "expected YYYY-MM-DDTHH:MM:SSZ, got `{expire}`"
    );
    let parsed_expire: jiff::Timestamp = expire.parse().unwrap();
    let delta = parsed_expire.as_second() - jiff::Timestamp::now().as_second();
    assert!(
        (86_340..=86_460).contains(&delta),
        "expected ~24h lease expiry, got `{expire}` (delta {delta}s)"
    );
}

fn assert_lease_delete_req(req: &CapturedUnary, expected_id: &str) {
    assert_eq!(req.path, "/containerd.services.leases.v1.Leases/Delete");
    assert_eq!(req.lease, None);
    let parsed = DeleteLeaseRequest::decode(req.body.as_slice()).unwrap();
    assert_eq!(parsed.id, expected_id);
    assert!(!parsed.sync);
}

fn sample_run_config(id: &str) -> RunConfig {
    RunConfig {
        id: id.to_owned(),
        image: "example.invalid/app:v1".to_owned(),
        parent_chain_id: "sha256:parent".to_owned(),
        labels: BTreeMap::new(),
        spec: super::sample_spec(NetworkMode::None),
        log_path: AbsolutePath::from_static("/tmp/sandbox.log"),
        timeout: Duration::from_secs(10),
    }
}

#[derive(Clone, Copy)]
enum DeleteOutcome {
    Ok,
    NotFound,
    Unavailable,
    RstStream,
    DropSocket,
}

fn send_created_lease(conn: &mut UnixStream, stream_id: u32, id: &str) {
    send_unary_ok(
        conn,
        stream_id,
        &CreateLeaseResponse {
            lease: Some(Lease {
                id: id.to_owned(),
                labels: BTreeMap::new(),
            }),
        },
    )
    .unwrap();
}

fn serve_create_and_start_task(conn: &mut UnixStream, container_id: &str) {
    let create_t = read_captured_unary(conn).unwrap();
    assert_eq!(create_t.path, "/containerd.services.tasks.v1.Tasks/Create");
    assert_eq!(create_t.lease, None);
    send_unary_ok(
        conn,
        create_t.stream_id,
        &CreateTaskResponse {
            container_id: container_id.to_owned(),
            pid: 123,
        },
    )
    .unwrap();

    let start_t = read_captured_unary(conn).unwrap();
    assert_eq!(start_t.path, "/containerd.services.tasks.v1.Tasks/Start");
    assert_eq!(start_t.lease, None);
    send_unary_ok(conn, start_t.stream_id, &StartResponse { pid: 123 }).unwrap();
}

fn accept_retry_lease_delete(listener: &UnixListener, lease_id: &str) -> UnixStream {
    let mut fresh = accept_h2(listener);
    let retry = read_captured_unary(&mut fresh).unwrap();
    assert_lease_delete_req(&retry, lease_id);
    send_unary_ok(&mut fresh, retry.stream_id, &Empty {}).unwrap();
    fresh
}

fn serve_create_and_start_success(
    listener: &UnixListener,
    container_id: &str,
    lease_id: &str,
    delete: DeleteOutcome,
) {
    let mut c = accept_h2(listener);

    let create_lease = read_captured_unary(&mut c).unwrap();
    assert_lease_create_req(&create_lease);
    send_created_lease(&mut c, create_lease.stream_id, lease_id);

    let prep = read_captured_unary(&mut c).unwrap();
    assert_eq!(
        prep.path,
        "/containerd.services.snapshots.v1.Snapshots/Prepare"
    );
    assert_eq!(prep.lease.as_deref(), Some(lease_id));
    send_unary_ok(
        &mut c,
        prep.stream_id,
        &PrepareSnapshotResponse {
            mounts: vec![Mount {
                r#type: "overlay".to_owned(),
                source: "overlay".to_owned(),
                target: String::new(),
                options: vec!["workdir=/work".to_owned()],
            }],
        },
    )
    .unwrap();

    let create_c = read_captured_unary(&mut c).unwrap();
    assert_eq!(
        create_c.path,
        "/containerd.services.containers.v1.Containers/Create"
    );
    assert_eq!(create_c.lease.as_deref(), Some(lease_id));
    send_unary_ok(
        &mut c,
        create_c.stream_id,
        &CreateContainerResponse { container: None },
    )
    .unwrap();

    let del_lease = read_captured_unary(&mut c).unwrap();
    assert_lease_delete_req(&del_lease, lease_id);
    let mut task_conn = match delete {
        DeleteOutcome::Ok => {
            send_unary_ok(&mut c, del_lease.stream_id, &Empty {}).unwrap();
            c
        }
        DeleteOutcome::NotFound => {
            send_grpc_error(&mut c, del_lease.stream_id, 5, "lease%20expired");
            c
        }
        DeleteOutcome::Unavailable => {
            send_grpc_error(&mut c, del_lease.stream_id, 14, "transient");
            c
        }
        DeleteOutcome::RstStream => {
            write_frame(
                &mut c,
                FRAME_RST_STREAM,
                0,
                del_lease.stream_id,
                &8_u32.to_be_bytes(),
            )
            .unwrap();
            finish_conn(c);
            accept_retry_lease_delete(listener, lease_id)
        }
        DeleteOutcome::DropSocket => {
            drop(c);
            accept_retry_lease_delete(listener, lease_id)
        }
    };

    serve_create_and_start_task(&mut task_conn, container_id);
    finish_conn(task_conn);
}

fn serve_prepare_failure(listener: &UnixListener, rst_stream: bool) {
    let lease_id = if rst_stream {
        "lease-prep-rst"
    } else {
        "lease-prep-err"
    };
    let mut c = accept_h2(listener);
    let cl = read_captured_unary(&mut c).unwrap();
    assert_lease_create_req(&cl);
    send_created_lease(&mut c, cl.stream_id, lease_id);
    let prep = read_captured_unary(&mut c).unwrap();
    assert_eq!(prep.lease.as_deref(), Some(lease_id));
    if rst_stream {
        write_frame(
            &mut c,
            FRAME_RST_STREAM,
            0,
            prep.stream_id,
            &8_u32.to_be_bytes(),
        )
        .unwrap();
    } else {
        send_grpc_error(&mut c, prep.stream_id, 5, "parent%20missing");
    }
    let dl = read_captured_unary(&mut c).unwrap();
    assert_lease_delete_req(&dl, lease_id);
    if rst_stream {
        send_unary_ok(&mut c, dl.stream_id, &Empty {}).unwrap();
    } else {
        send_grpc_error(&mut c, dl.stream_id, 14, "delete ignored");
    }
    finish_conn(c);
}

fn serve_create_failure(listener: &UnixListener, drop_socket: bool) {
    let lease_id = if drop_socket {
        "lease-drop-err"
    } else {
        "lease-create-err"
    };
    let mut c = accept_h2(listener);
    let cl = read_captured_unary(&mut c).unwrap();
    send_created_lease(&mut c, cl.stream_id, lease_id);
    let prep = read_captured_unary(&mut c).unwrap();
    assert_eq!(prep.lease.as_deref(), Some(lease_id));
    send_unary_ok(
        &mut c,
        prep.stream_id,
        &PrepareSnapshotResponse { mounts: Vec::new() },
    )
    .unwrap();
    let cc = read_captured_unary(&mut c).unwrap();
    assert_eq!(cc.lease.as_deref(), Some(lease_id));
    if drop_socket {
        drop(c);
        let mut fresh = accept_h2(listener);
        let dl = read_captured_unary(&mut fresh).unwrap();
        assert_lease_delete_req(&dl, lease_id);
        send_unary_ok(&mut fresh, dl.stream_id, &Empty {}).unwrap();
        finish_conn(fresh);
    } else {
        send_grpc_error(&mut c, cc.stream_id, 6, "already%20exists");
        let dl = read_captured_unary(&mut c).unwrap();
        assert_lease_delete_req(&dl, lease_id);
        send_unary_ok(&mut c, dl.stream_id, &Empty {}).unwrap();
        finish_conn(c);
    }
}

fn serve_invalid_lease_responses(listener: &UnixListener) {
    let bad_responses = [
        CreateLeaseResponse { lease: None },
        CreateLeaseResponse {
            lease: Some(Lease::default()),
        },
        CreateLeaseResponse {
            lease: Some(Lease {
                id: "bad\nlease".to_owned(),
                labels: BTreeMap::new(),
            }),
        },
    ];
    for resp in bad_responses {
        let mut c = accept_h2(listener);
        let cl = read_captured_unary(&mut c).unwrap();
        assert_lease_create_req(&cl);
        send_unary_ok(&mut c, cl.stream_id, &resp).unwrap();
        finish_conn(c);
    }
}

fn serve_create_and_start_failures(listener: &UnixListener) {
    serve_prepare_failure(listener, false);
    serve_prepare_failure(listener, true);
    serve_create_failure(listener, false);
    serve_create_failure(listener, true);
    serve_invalid_lease_responses(listener);
}

#[test]
fn create_and_start_holds_gc_lease_across_prepare_and_create() {
    let dir = TestDir::new();
    let socket = dir.path().join("lease.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let success_cases = [
        ("box-ok", "lease-42", DeleteOutcome::Ok),
        ("box-ok-not-found", "lease-43", DeleteOutcome::NotFound),
        ("box-ok-del-err", "lease-44", DeleteOutcome::Unavailable),
        ("box-ok-del-rst", "lease-45", DeleteOutcome::RstStream),
        ("box-ok-del-drop", "lease-46", DeleteOutcome::DropSocket),
    ];
    let server = thread::spawn(move || {
        serve_version_conn(&listener, "v2.0.0");
        for (id, lease_id, outcome) in success_cases {
            serve_create_and_start_success(&listener, id, lease_id, outcome);
        }
        serve_create_and_start_failures(&listener);
    });

    let client = Client::connect(&socket, "ns-lease").unwrap();
    for (id, _, _) in success_cases {
        client.create_and_start(&sample_run_config(id)).unwrap();
    }

    let failure_cases = [
        ("box-prep-err", "parent missing"),
        ("box-prep-rst", "CANCEL"),
        ("box-create-err", "already exists"),
        ("box-drop-err", "creating container `box-drop-err`"),
        ("box-none-lease", "no lease ID"),
        ("box-empty-lease", "no lease ID"),
        ("box-bad-lease", "not valid ASCII gRPC metadata"),
    ];
    for (id, expected) in failure_cases {
        let err = client.create_and_start(&sample_run_config(id)).unwrap_err();
        assert!(err.contains(expected), "for `{id}`, got: {err}");
    }

    server.join().unwrap();
}
