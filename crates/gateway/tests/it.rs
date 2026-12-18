#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]

use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use gateway::{Arrival, Put, Session};
use schema::frame;
use schema::ir::{AbsolutePath, GpuModel};
use schema::sandbox::op::OpReply;
use schema::sandbox::tree::Limits;
use schema::sandbox::{
    Hello, HelloReply, MAX_MODEL_REQUEST_BYTES, MAX_MODEL_REQUESTS_IN_FLIGHT, MAX_OP_PAYLOAD_BYTES,
    OpPayloadLimit, PROTOCOL_VERSION, RelativePath, ToSandbox, file_mode,
};
use serde_json::{Value, json};
use stdx::time::{Clock, Machine};
use test_support::{HUNG, TestDir, carried_pair, hung};

#[expect(
    clippy::missing_assert_message,
    reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
              xtask/tests/it/tidy_repository/exempt.rs lists"
)]
fn open_pair(
    ops: Option<OpPayloadLimit>,
    models: bool,
) -> (Session<Machine>, Receiver<Arrival>, UnixStream) {
    let (carried, mut peer) = carried_pair();
    let (tx, rx) = mpsc::channel();
    frame::write(&mut peer, &Hello { gpus: None }, &[]).unwrap();
    let session = Session::open(
        carried,
        (&Machine, hung()),
        ops,
        models,
        tx,
        |a| a,
        || false,
    )
    .unwrap();
    let (reply, _) = frame::read::<HelloReply>(&mut peer).unwrap().unwrap();
    assert_eq!(reply, HelloReply::Accepted);
    (session, rx, peer)
}

fn next_arrival(rx: &Receiver<Arrival>) -> Arrival {
    rx.recv_timeout(HUNG).unwrap()
}

fn wait_ended(rx: &Receiver<Arrival>) -> String {
    loop {
        if let Arrival::Ended { reason } = next_arrival(rx) {
            return reason;
        }
    }
}

fn open_raw(
    by: Duration,
    stopped: bool,
    send: impl FnOnce(&mut UnixStream),
) -> (std::io::Result<Session<Machine>>, UnixStream) {
    let (carried, mut peer) = carried_pair();
    send(&mut peer);
    let (tx, _rx) = mpsc::channel();
    let res = Session::open(carried, (&Machine, by), None, false, tx, |a| a, || stopped);
    (res, peer)
}

#[test]
fn hellos() {
    let gpu = GpuModel::try_from("NVIDIA H100".to_owned()).unwrap();
    let (res, mut peer) = open_raw(hung(), false, |p| {
        let hello = Hello {
            gpus: Some(vec![gpu.clone()]),
        };
        frame::write(p, &hello, &[]).unwrap();
    });
    let session = res.unwrap();
    assert_eq!(session.gpus(), Some(&[gpu][..]));
    assert_eq!(
        frame::read::<HelloReply>(&mut peer).unwrap().unwrap().0,
        HelloReply::Accepted
    );
    drop(session);

    let (res, mut peer) = open_raw(hung(), false, |p| {
        frame::write(p, &json!({ "version": PROTOCOL_VERSION + 1 }), &[]).unwrap();
    });
    assert_eq!(res.unwrap_err().kind(), ErrorKind::InvalidData);
    assert!(matches!(
        frame::read::<HelloReply>(&mut peer).unwrap().unwrap().0,
        HelloReply::Refused { .. }
    ));

    let (carried, peer) = carried_pair();
    drop(peer);
    let (tx, _rx) = mpsc::channel();
    assert_eq!(
        Session::open(
            carried,
            (&Machine, hung()),
            None,
            false,
            tx,
            |a| a,
            || false
        )
        .unwrap_err()
        .kind(),
        ErrorKind::UnexpectedEof
    );

    let (res, _peer) = open_raw(Machine.now(), false, |_| {});
    assert_eq!(res.unwrap_err().kind(), ErrorKind::TimedOut);

    // Stopped cancels even when a valid hello is already buffered, writing no reply.
    let (res, mut peer) = open_raw(hung(), true, |p| {
        frame::write(p, &Hello { gpus: None }, &[]).unwrap();
    });
    assert_eq!(res.unwrap_err().kind(), ErrorKind::Other);
    peer.set_read_timeout(Some(HUNG)).unwrap();
    assert!(matches!(
        frame::read::<HelloReply>(&mut peer),
        Ok(None) | Err(_)
    ));
}

type RawFrame = (Value, Vec<u8>);

fn collect_case(frames: Vec<RawFrame>, limits: Limits) -> (std::io::Result<()>, Vec<String>) {
    let dir = TestDir::new();
    let dest = dir.path().join("out");
    let (mut session, _rx, mut peer) = open_pair(None, false);
    let responder = thread::spawn(move || {
        let (ToSandbox::Collect { stream, .. }, _) =
            frame::read::<ToSandbox>(&mut peer).unwrap().unwrap()
        else {
            panic!("expected Collect");
        };
        for (mut msg, body) in frames {
            msg["stream"] = json!(stream);
            if frame::write(&mut peer, &msg, &body).is_err() {
                break;
            }
        }
        // Hold peer open until the gateway finishes or aborts the session.
        let _ = frame::read::<ToSandbox>(&mut peer);
    });
    let path = AbsolutePath::try_from("/pumpkin/out".to_owned()).unwrap();
    let result = session.collect(&path, &dest, limits, hung());
    drop(session);
    responder.join().unwrap();
    let files = if dest.exists() {
        test_support::files(&dest)
    } else {
        Vec::new()
    };
    (result, files)
}

#[test]
fn trees_and_protocol() {
    let limits = Limits {
        bytes: 8,
        entries: 3,
    };
    let dir_e = |p: &str| {
        (
            json!({ "type": "entry", "entry": { "kind": "dir", "path": p, "mode": "0755" } }),
            vec![],
        )
    };
    let file_e = |p: &str, sz: u64| {
        (
            json!({ "type": "entry", "entry": { "kind": "file", "path": p, "size": sz, "mode": "0644" } }),
            vec![],
        )
    };
    let data_f = |b: &[u8]| (json!({ "type": "data" }), b.to_vec());
    let end_f = || (json!({ "type": "end" }), vec![]);

    // Happy-path tree collect.
    let (res, files) = collect_case(
        vec![dir_e("a"), file_e("a/b", 2), data_f(b"hi"), end_f()],
        limits,
    );
    assert!(res.is_ok());
    assert_eq!(files, vec!["a/b"]);

    // Security & malformed-tree rejections abort the session.
    let bad_trees = vec![
        vec![file_e("../escape", 1), data_f(b"x"), end_f()],
        vec![file_e("/etc/x", 0)],
        vec![(
            json!({ "type": "entry", "entry": { "kind": "link", "path": "a" } }),
            vec![],
        )],
        vec![(
            json!({ "type": "entry", "entry": { "kind": "file", "path": "f", "size": 0, "mode": "04755" } }),
            vec![],
        )],
        vec![dir_e("a/b")],
        vec![file_e("a", 0), dir_e("a/b")],
        vec![data_f(b"x")],
        vec![file_e("f", 1), data_f(b"too long")],
        vec![file_e("f", 1), data_f(b""), data_f(b"x"), end_f()],
        vec![file_e("f", 2), end_f()],
        vec![dir_e("a"), (json!({ "type": "done" }), vec![])],
    ];
    for frames in bad_trees {
        let (res, _) = collect_case(frames, limits);
        assert_eq!(res.unwrap_err().kind(), ErrorKind::ConnectionAborted);
    }

    // Byte & entry limits return FileTooLarge without killing the session.
    let (res, _) = collect_case(vec![file_e("big", 9)], limits);
    assert_eq!(res.unwrap_err().kind(), ErrorKind::FileTooLarge);
    let (res, _) = collect_case(vec![dir_e("a"), dir_e("b"), dir_e("c"), dir_e("d")], limits);
    assert_eq!(res.unwrap_err().kind(), ErrorKind::FileTooLarge);

    // Out-of-turn frame and unknown stream ID abort the session.
    for bad in [
        json!({ "type": "end", "stream": 1 }),
        json!({ "type": "done", "stream": 99 }),
        json!({ "type": "done", "stream": 0 }),
    ] {
        let (mut session, rx, mut peer) = open_pair(None, false);
        let t = thread::spawn(move || {
            let _ = frame::read::<ToSandbox>(&mut peer);
            let _ = frame::write(&mut peer, &bad, &[]);
        });
        assert_eq!(
            session.freeze(hung()).unwrap_err().kind(),
            ErrorKind::ConnectionAborted
        );
        let _ = wait_ended(&rx);
        drop(session);
        t.join().unwrap();
    }
}

#[test]
fn ops() {
    let limit = OpPayloadLimit::try_from(4).unwrap();
    let call = |op: u32, size: u64| json!({ "type": "op", "op": op, "call": { "kind": "call", "grant": "train", "arguments": {} }, "size": size });

    // Over-limit payload is refused after draining, then a valid op and a too-long reply recover.
    let (mut session, rx, mut peer) = open_pair(Some(limit), false);
    frame::write(&mut peer, &call(1, 5), &[]).unwrap();
    frame::write(&mut peer, &json!({ "type": "op_data", "op": 1 }), b"abcde").unwrap();
    let Arrival::Refused(refused) = next_arrival(&rx) else {
        panic!("expected Refused");
    };
    session.refuse(refused, hung()).unwrap();
    let (ToSandbox::OpReply { op: 1, .. }, _) = frame::read(&mut peer).unwrap().unwrap() else {
        panic!("expected op 1 reply");
    };

    frame::write(&mut peer, &call(2, 4), &[]).unwrap();
    frame::write(&mut peer, &json!({ "type": "op_data", "op": 2 }), b"abcd").unwrap();
    let Arrival::Op(incoming) = next_arrival(&rx) else {
        panic!("expected Op");
    };
    let huge = "x".repeat(schema::frame::MAX_MESSAGE_BYTES + 1);
    assert_eq!(
        session
            .reply(incoming, OpReply::refused(huge), hung())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    // Gateway automatically sent a short refusal and kept the session alive.
    let (ToSandbox::OpReply { op: 2, .. }, _) = frame::read(&mut peer).unwrap().unwrap() else {
        panic!("expected op 2 refusal");
    };
    drop(peer);
    let _ = wait_ended(&rx);
    drop(session);

    // Protocol-breaking op sequences abort the session (including passive ops=None).
    let bad_ops: Vec<(Option<OpPayloadLimit>, Vec<RawFrame>)> = vec![
        (None, vec![(call(1, 0), vec![])]),
        (
            Some(limit),
            vec![(json!({ "type": "op_data", "op": 1 }), b"x".to_vec())],
        ),
        (
            Some(limit),
            vec![(call(1, MAX_OP_PAYLOAD_BYTES + 1), vec![])],
        ),
        (
            Some(limit),
            vec![(
                json!({ "type": "op", "op": 1, "call": { "kind": "status", "job": 1 }, "size": 2 }),
                vec![],
            )],
        ),
        (
            Some(limit),
            vec![
                (call(1, 2), vec![]),
                (json!({ "type": "op_data", "op": 1 }), b"abc".to_vec()),
            ],
        ),
        (
            Some(limit),
            vec![(call(1, 0), vec![]), (call(2, 0), vec![])],
        ),
    ];
    for (opt, frames) in bad_ops {
        assert_protocol_abort(opt, false, frames);
    }
}

#[expect(
    clippy::missing_assert_message,
    reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
              xtask/tests/it/tidy_repository/exempt.rs lists"
)]
fn assert_protocol_abort(ops: Option<OpPayloadLimit>, models: bool, frames: Vec<RawFrame>) {
    let (session, rx, mut peer) = open_pair(ops, models);
    for (msg, body) in frames {
        if frame::write(&mut peer, &msg, &body).is_err() {
            break;
        }
    }
    assert!(wait_ended(&rx).contains("broke the protocol"));
    drop(session);
}

#[test]
fn model_requests() {
    let req = |id: u32, size: u64| json!({ "type": "model_request", "request": id, "method": "POST", "path": "/", "headers": [["content-type", "application/json"]], "size": size });

    // Full flight of 7 released allows an 8th request.
    let (session, rx, mut peer) = open_pair(None, true);
    for id in 0..u32::try_from(MAX_MODEL_REQUESTS_IN_FLIGHT).unwrap() {
        frame::write(&mut peer, &req(id, 2), &[]).unwrap();
        frame::write(
            &mut peer,
            &json!({ "type": "model_data", "request": id }),
            b"{}",
        )
        .unwrap();
    }
    let mut responses = Vec::new();
    for _ in 0..MAX_MODEL_REQUESTS_IN_FLIGHT {
        let Arrival::ModelRequest(incoming) = next_arrival(&rx) else {
            panic!("expected ModelRequest");
        };
        assert_eq!(incoming.request.body, b"{}");
        let mut resp = incoming.respond(200, vec![], (&Machine, hung())).unwrap();
        resp.send(b"ok").unwrap();
        responses.push(resp);
    }
    for resp in responses {
        resp.end().unwrap();
    }
    frame::write(&mut peer, &req(99, 0), &[]).unwrap();
    let Arrival::ModelRequest(extra) = next_arrival(&rx) else {
        panic!("expected 8th ModelRequest");
    };
    extra
        .respond(200, vec![], (&Machine, hung()))
        .unwrap()
        .cut()
        .unwrap();
    drop(peer);
    let _ = wait_ended(&rx);
    drop(session);

    let (session, rx, mut peer) = open_pair(None, true);
    frame::write(&mut peer, &req(1, 0), &[]).unwrap();
    let Arrival::ModelRequest(incoming) = next_arrival(&rx) else {
        panic!("expected ModelRequest");
    };
    assert_eq!(
        incoming
            .respond(200, vec![], (&Machine, Duration::ZERO))
            .unwrap_err()
            .kind(),
        ErrorKind::TimedOut
    );
    drop(session);
}

#[test]
fn model_rejections() {
    let req = |id: u32, size: u64| json!({ "type": "model_request", "request": id, "method": "POST", "path": "/", "headers": [["content-type", "application/json"]], "size": size });
    let over_flight: Vec<RawFrame> = (0..=u32::try_from(MAX_MODEL_REQUESTS_IN_FLIGHT).unwrap())
        .map(|id| (req(id, 0), vec![]))
        .collect();
    let mut bad_header = req(1, 0);
    bad_header["headers"] = json!([["X-Upper", "v"]]);
    for (models, frames) in [
        (false, vec![(req(1, 0), vec![])]),
        (true, vec![(req(1, 1), vec![]), (req(1, 1), vec![])]),
        (
            true,
            vec![(json!({ "type": "model_data", "request": 1 }), b"x".to_vec())],
        ),
        (true, vec![(bad_header, vec![])]),
        (true, vec![(req(1, MAX_MODEL_REQUEST_BYTES + 1), vec![])]),
        (
            true,
            vec![
                (req(1, 2), vec![]),
                (
                    json!({ "type": "model_data", "request": 1 }),
                    b"abc".to_vec(),
                ),
            ],
        ),
        (true, over_flight),
    ] {
        assert_protocol_abort(None, models, frames);
    }
}

#[derive(Clone, Debug)]
struct FakeClock {
    now: Arc<AtomicU64>,
    step: Duration,
    look: Option<Duration>,
}

impl FakeClock {
    fn new(look: Option<Duration>) -> Self {
        Self {
            now: Arc::new(AtomicU64::new(0)),
            step: Duration::ZERO,
            look,
        }
    }

    fn stepping(step: Duration, look: Option<Duration>) -> Self {
        Self {
            now: Arc::new(AtomicU64::new(0)),
            step,
            look,
        }
    }

    fn advance(&self, delta: Duration) {
        self.now
            .fetch_add(u64::try_from(delta.as_nanos()).unwrap(), Ordering::Release);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        let nanos = if self.step.is_zero() {
            self.now.load(Ordering::Acquire)
        } else {
            self.now.fetch_add(
                u64::try_from(self.step.as_nanos()).unwrap(),
                Ordering::AcqRel,
            )
        };
        Duration::from_nanos(nanos)
    }

    fn realtime(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + self.now()
    }

    fn look(&self) -> Option<Duration> {
        self.look
    }
}

#[expect(
    clippy::missing_assert_message,
    reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
              xtask/tests/it/tidy_repository/exempt.rs lists"
)]
fn open_with_clock(
    clock: &FakeClock,
    ops: Option<OpPayloadLimit>,
) -> (Session<FakeClock>, Receiver<Arrival>, UnixStream) {
    let (carried, mut peer) = carried_pair();
    let (tx, rx) = mpsc::channel();
    frame::write(&mut peer, &Hello { gpus: None }, &[]).unwrap();
    let session = Session::open(
        carried,
        (clock, Duration::from_secs(60)),
        ops,
        false,
        tx,
        |a| a,
        || false,
    )
    .unwrap();
    assert_eq!(
        frame::read::<HelloReply>(&mut peer).unwrap().unwrap().0,
        HelloReply::Accepted
    );
    (session, rx, peer)
}

#[test]
fn hello_and_write_deadlines() {
    // `read_hello` bounds each poll by `left`, not `look.min(POLL)`, when `left` is shorter.
    let (carried, _peer) = carried_pair();
    let (tx, _rx) = mpsc::channel();
    let stepping = FakeClock::stepping(Duration::from_micros(10), Some(HUNG));
    let started = Instant::now();
    let err = Session::open(
        carried,
        (&stepping, Duration::from_micros(200)),
        None,
        false,
        tx,
        |a| a,
        || false,
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_millis(100));

    // Stalled large `put` times out in non-mutating `Until::write` and ends the session.
    let (mut session, rx, _peer) = open_pair(None, false);
    let payload = vec![b'x'; 4 << 20];
    let dir = AbsolutePath::try_from("/in".to_owned()).unwrap();
    let file = RelativePath::try_from("big".to_owned()).unwrap();
    let err = session
        .put(
            &dir,
            [Put::File(file, file_mode(), &payload)],
            Machine.now() + Duration::from_millis(30),
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    assert!(err.to_string().contains("didn't take what was sent"));
    assert!(wait_ended(&rx).contains("didn't take what was sent"));
    assert_eq!(
        session.freeze(hung()).unwrap_err().kind(),
        ErrorKind::ConnectionAborted
    );
    drop(session);
}

#[test]
fn deadlines() {
    // `freeze` expires promptly once `FakeClock` advances to its deadline.
    let clock = FakeClock::new(Some(Duration::from_millis(5)));
    let (mut session, rx, mut peer) = open_with_clock(&clock, None);
    let peer_clock = clock.clone();
    let responder = thread::spawn(move || {
        let (ToSandbox::Freeze { .. }, _) = frame::read::<ToSandbox>(&mut peer).unwrap().unwrap()
        else {
            panic!("expected Freeze");
        };
        peer_clock.advance(Duration::from_secs(30));
        let _ = frame::read::<ToSandbox>(&mut peer);
    });
    let err = session.freeze(Duration::from_secs(30)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    assert!(wait_ended(&rx).contains("didn't answer"));
    assert_eq!(
        session.freeze(Duration::from_secs(60)).unwrap_err().kind(),
        ErrorKind::ConnectionAborted
    );
    drop(session);
    responder.join().unwrap();

    // Op reply past its `FakeClock` deadline fails without sending a frame.
    let clock = FakeClock::new(Some(Duration::from_millis(5)));
    let (mut session, rx, mut peer) = open_with_clock(&clock, Some(OpPayloadLimit::NONE));
    frame::write(
        &mut peer,
        &json!({ "type": "op", "op": 1, "call": { "kind": "call", "grant": "train", "arguments": {} }, "size": 0 }),
        &[],
    )
    .unwrap();
    let Arrival::Op(incoming) = next_arrival(&rx) else {
        panic!("expected Op");
    };
    clock.advance(Duration::from_secs(10));
    let err = session
        .reply(
            incoming,
            OpReply::refused("late".to_owned()),
            Duration::from_secs(10),
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    assert!(matches!(
        frame::read::<ToSandbox>(&mut peer),
        Ok(None) | Err(_)
    ));
    drop(session);
}
