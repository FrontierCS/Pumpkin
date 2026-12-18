#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::io::{self, BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use carrier::attested::{GatewayAddress, Listener};
use carrier::socket::Sockets;
use carrier::tunnel::{Dialer, listen as tunnel_listen, relay as tunnel_relay};
use carrier::{Carried, Pending, Wait};
use schema::frame;
use schema::ir::{CompanionName, Name};
use schema::sandbox::{
    Admission, Attestation, Endpoint, Listening, PROTOCOL_VERSION, PrivateDial, RegistrationGrant,
    SOCKET_NAME, SocketDial, TlsIdentity, read_grant, read_route,
};
use serde_json::{Value, json};
use stdx::Deadline;
use test_support::{HUNG, TestDir, edge, relayed};

fn hung() -> Deadline {
    Deadline::after(HUNG)
}

fn connect_by(pending: Pending, deadline: Deadline) -> io::Result<Carried> {
    let left = || deadline.remaining();
    let unstopped = || false;
    pending.connect(Wait {
        left: &left,
        stopped: &unstopped,
    })
}

fn connect_stopped(pending: Pending) -> io::Result<Carried> {
    let left = || Some(HUNG);
    let stopped = || true;
    pending.connect(Wait {
        left: &left,
        stopped: &stopped,
    })
}

fn read_line(carried: &Carried) -> String {
    let mut line = String::new();
    BufReader::new(carried).read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

fn name(value: &str) -> Name {
    Name::try_from(value.to_owned()).unwrap()
}

fn companion(value: &str) -> CompanionName {
    CompanionName::try_from(value.to_owned()).unwrap()
}

fn endpoint(port: u16) -> Endpoint {
    Endpoint::try_new(edge::NAME.to_owned(), port).unwrap()
}

#[test]
fn sockets() {
    let dir = TestDir::new();
    let root = dir.path().join("sockets");
    let sockets = Sockets::create(root.clone()).unwrap();
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let (SocketDial { dir: sb_dir }, pending) = sockets.issue(&name("a")).unwrap();
    let socket = sb_dir.join(SOCKET_NAME);
    assert_eq!(
        std::fs::metadata(&sb_dir).unwrap().permissions().mode() & 0o777,
        0o711
    );
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o666
    );

    let peer = thread::spawn({
        let socket = socket.clone();
        move || {
            let mut stream = carrier::socket::dial(&socket).unwrap();
            writeln!(stream, "from a").unwrap();
        }
    });
    let carried = connect_by(pending, hung()).unwrap();
    assert_eq!(read_line(&carried), "from a");
    peer.join().unwrap();

    // Accepted socket is unlinked immediately.
    assert_eq!(
        carrier::socket::dial(&socket).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    // Stop and expired deadline both fail without accepting.
    let (_, stopped_pending) = sockets.issue(&name("stop")).unwrap();
    assert_eq!(
        connect_stopped(stopped_pending).unwrap_err().kind(),
        ErrorKind::Other
    );

    let (_, late_pending) = sockets.issue(&name("late")).unwrap();
    assert_eq!(
        connect_by(late_pending, Deadline::after(Duration::ZERO))
            .unwrap_err()
            .kind(),
        ErrorKind::TimedOut
    );

    drop(sockets);
    assert!(!root.exists());
}

#[test]
fn gateway_addresses() {
    for ok in ["127.0.0.1:0", "10.0.0.7:7433", "[::1]:7433"] {
        assert!(GatewayAddress::try_from(ok.parse::<SocketAddr>().unwrap()).is_ok());
    }
    for bad in ["0.0.0.0:7433", "[::]:7433", "[::ffff:0.0.0.0]:7433"] {
        assert!(GatewayAddress::try_from(bad.parse::<SocketAddr>().unwrap()).is_err());
    }
}

fn present_raw(address: SocketAddr, body: &[u8]) -> Admission {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(HUNG)).unwrap();
    frame::write(&mut stream, &json!({ "version": PROTOCOL_VERSION }), body).unwrap();
    frame::read::<Admission>(&mut stream).unwrap().unwrap().0
}

#[test]
fn attested() {
    let loopback = GatewayAddress::try_from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let listener = Listener::bind(&loopback).unwrap();
    let (PrivateDial { gateway }, unattested) = listener.issue(hung());
    let pending = unattested.admitting(|att, peer| {
        if att.bytes() != b"sandbox-a" {
            return Err("wrong sandbox".to_owned());
        }
        if peer != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(format!("wrong peer {peer}"));
        }
        Ok(())
    });

    let (_, wrong_ip) = listener.issue(hung());
    let wrong_ip_pending = wrong_ip.admitting(|_, peer| {
        (peer == IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)))
            .then_some(())
            .ok_or_else(|| "wrong ip".to_owned())
    });
    for body in [b"" as &[u8], b"other", b"any"] {
        assert!(matches!(
            present_raw(gateway, body),
            Admission::Refused { .. }
        ));
    }
    let timed_out = connect_by(wrong_ip_pending, Deadline::after(Duration::ZERO)).unwrap_err();
    assert_eq!(timed_out.kind(), ErrorKind::TimedOut);
    assert!(timed_out.to_string().contains("wrong ip"));

    // Real both-ends dial + admission + bidirectional bytes, then replay refused.
    let attestation = Attestation::try_from(b"sandbox-a".to_vec()).unwrap();
    let sandbox = thread::spawn(move || {
        let mut carried = carrier::attested::dial(gateway, &attestation).unwrap();
        writeln!(carried, "hello attested").unwrap();
    });
    let carried = connect_by(pending, hung()).unwrap();
    assert_eq!(read_line(&carried), "hello attested");
    sandbox.join().unwrap();

    let replay = Attestation::try_from(b"sandbox-a".to_vec()).unwrap();
    assert!(carrier::attested::dial(gateway, &replay).is_err());

    // Stop cancels wait; dropping listener closes listening port.
    let (_, stop_unattested) = listener.issue(hung());
    let stop_pending = stop_unattested.admitting(|_, _| Err("no".to_owned()));
    assert_eq!(
        connect_stopped(stop_pending).unwrap_err().kind(),
        ErrorKind::Other
    );

    drop(listener);
    assert_eq!(
        TcpStream::connect(gateway).unwrap_err().kind(),
        ErrorKind::ConnectionRefused
    );
}

#[test]
fn attested_early_and_duplicate() {
    let loopback = GatewayAddress::try_from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let listener = Listener::bind(&loopback).unwrap();
    let (saw_early_tx, saw_early_rx) = mpsc::channel();
    let (PrivateDial { gateway }, probe_unattested) = listener.issue(hung());
    let probe_pending = probe_unattested.admitting(move |att, _| {
        if att.bytes() == b"early" {
            let _ = saw_early_tx.send(());
        }
        Err("not mine".to_owned())
    });

    // Presentation arriving before `admitting()` waits for its check.
    let (_, early_unattested) = listener.issue(hung());
    let mut early_peer = TcpStream::connect(gateway).unwrap();
    early_peer.set_read_timeout(Some(HUNG)).unwrap();
    frame::write(
        &mut early_peer,
        &json!({ "version": PROTOCOL_VERSION }),
        b"early",
    )
    .unwrap();
    saw_early_rx.recv_timeout(HUNG).unwrap();

    let (admitted_tx, admitted_rx) = mpsc::channel();
    let early_pending = early_unattested.admitting(move |att, _| {
        if att.bytes() == b"early" {
            let _ = admitted_tx.send(());
            Ok(())
        } else {
            Err("not early".to_owned())
        }
    });
    admitted_rx.recv_timeout(HUNG).unwrap();

    // A duplicate while the first is still queued is refused before `connect()` takes it.
    assert!(matches!(
        present_raw(gateway, b"early"),
        Admission::Refused { message } if message.contains("presented already")
    ));
    drop(probe_pending);

    let early_carried = connect_by(early_pending, hung()).unwrap();
    assert_eq!(
        frame::read::<Admission>(&mut early_peer)
            .unwrap()
            .unwrap()
            .0,
        Admission::Admitted
    );
    writeln!(early_peer, "from early").unwrap();
    assert_eq!(read_line(&early_carried), "from early");
}

#[test]
fn tunnel() {
    let dialer = Dialer::new(edge::client());
    let (Listening { grant }, unreached) = dialer.issue().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let listen_addr = listener.local_addr().unwrap();
    let port = edge::front(listen_addr);

    let server = thread::spawn(move || {
        let mut carried = tunnel_listen(&listener, (&grant, None), hung()).unwrap();
        writeln!(carried, "from tunnel").unwrap();
    });

    // Wrong grant is rejected (closed without admission); real dialer succeeds after it.
    let mut intruder = TcpStream::connect(listen_addr).unwrap();
    intruder.set_read_timeout(Some(HUNG)).unwrap();
    frame::write(
        &mut intruder,
        &json!({ "version": PROTOCOL_VERSION }),
        &[0x99; 16],
    )
    .unwrap();
    assert!(matches!(
        frame::read::<Value>(&mut intruder),
        Ok(None) | Err(_)
    ));

    let carried = connect_by(unreached.at(endpoint(port)), hung()).unwrap();
    assert_eq!(read_line(&carried), "from tunnel");
    server.join().unwrap();

    // Untrusted TLS edge fails fast as InvalidData without retrying.
    let bad_dialer = Dialer::new(tls::Client::trusting_roots(&[]));
    let (_, bad_unreached) = bad_dialer.issue().unwrap();
    let dummy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let dummy_port = edge::front(dummy.local_addr().unwrap());
    assert_eq!(
        connect_by(bad_unreached.at(endpoint(dummy_port)), hung())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );

    // Stopped wait and expired deadline fail cleanly.
    let (_, stop_unreached) = dialer.issue().unwrap();
    assert_eq!(
        connect_stopped(stop_unreached.at(endpoint(dummy_port)))
            .unwrap_err()
            .kind(),
        ErrorKind::Other
    );
    let (_, late_unreached) = dialer.issue().unwrap();
    assert_eq!(
        connect_by(
            late_unreached.at(endpoint(dummy_port)),
            Deadline::after(Duration::ZERO),
        )
        .unwrap_err()
        .kind(),
        ErrorKind::TimedOut
    );
}

#[test]
fn tunnel_claim_and_refusal() {
    let dialer = Dialer::new(edge::client());

    // `Dialed::claim` honors both `stopped` and `wait.left` expiring mid-wait.
    for stop_mode in [true, false] {
        let (_, unreached) = dialer.issue().unwrap();
        let (got_grant_tx, got_grant_rx) = mpsc::channel();
        let port = edge::front_of(move |mut stream| {
            if read_grant(&mut stream).is_ok() {
                let _ = got_grant_tx.send(());
                let _ = stream.read(&mut [0]);
            }
        });
        let flag = Arc::new(AtomicBool::new(false));
        let trigger_flag = Arc::clone(&flag);
        let trigger = thread::spawn(move || {
            got_grant_rx.recv_timeout(HUNG).unwrap();
            trigger_flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let left = || (stop_mode || !flag.load(Ordering::Acquire)).then_some(HUNG);
        let stopped = || stop_mode && flag.load(Ordering::Acquire);
        let error = unreached
            .at(endpoint(port))
            .connect(Wait {
                left: &left,
                stopped: &stopped,
            })
            .unwrap_err();
        trigger.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            error.kind(),
            if stop_mode {
                ErrorKind::Other
            } else {
                ErrorKind::TimedOut
            }
        );
    }

    // `Admission::Refused` fails fast as InvalidData without retrying.
    let (_, refused_unreached) = dialer.issue().unwrap();
    let refused_port = edge::front_of(|mut stream| {
        if read_grant(&mut stream).is_ok() {
            let _ = frame::write(
                &mut stream,
                &Admission::Refused {
                    message: "wrong sandbox".to_owned(),
                },
                &[],
            );
        }
    });
    let refused = connect_by(refused_unreached.at(endpoint(refused_port)), hung()).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData);
    assert!(refused.to_string().contains("wrong sandbox"));
}

#[test]
fn tunnel_listen_deadline_and_retry() {
    let dialer = Dialer::new(edge::client());

    // `tunnel::listen` exits past its deadline even under continuous connects.
    let flood_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let flood_addr = flood_listener.local_addr().unwrap();
    let stop_flood = Arc::new(AtomicBool::new(false));
    let flood_flag = Arc::clone(&stop_flood);
    let flooder = thread::spawn(move || {
        while !flood_flag.load(Ordering::Relaxed) {
            let _ = TcpStream::connect(flood_addr);
        }
    });
    let err = tunnel_listen(
        &flood_listener,
        (&RegistrationGrant::from([0x11; 16]), None),
        Deadline::after(Duration::from_millis(20)),
    )
    .unwrap_err();
    assert!(err.contains("no gateway claimed"));
    stop_flood.store(true, Ordering::Relaxed);
    drop(flood_listener);
    flooder.join().unwrap();

    // Closing before admission is retryable and succeeds on the next dial.
    let (Listening { grant: retry_grant }, retry_unreached) = dialer.issue().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&attempts);
    let retry_port = edge::front_of(move |mut stream| {
        if read_grant(&mut stream).ok().flatten() != Some(retry_grant.clone()) {
            return;
        }
        if seen.fetch_add(1, Ordering::AcqRel) == 0 {
            return;
        }
        frame::write(&mut stream, &Admission::Admitted, &[]).unwrap();
        let _ = writeln!(stream, "second try");
    });
    let retried = connect_by(retry_unreached.at(endpoint(retry_port)), hung()).unwrap();
    assert_eq!(read_line(&retried), "second try");
    assert_eq!(attempts.load(Ordering::Acquire), 2);
}

#[test]
fn relay() {
    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    assert!(tunnel_relay(occupied.local_addr().unwrap(), vec![]).is_err());
    drop(occupied);

    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    tunnel_relay(addr, vec![companion("web"), companion("db")]).unwrap();

    // Unknown companion, malformed routes, and truncated routes are refused without answer.
    for route in [b"cache\n" as &[u8], b"BAD!\n", b"\n", b"web"] {
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(HUNG)).unwrap();
        peer.write_all(route).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut answer = Vec::new();
        assert_eq!(peer.read_to_end(&mut answer).unwrap(), 0);
    }
}

fn unread(transcripts: &[&[u8]], grant: &RegistrationGrant) -> bool {
    let needles: &[&[u8]] = &[grant.bytes(), b"version", b"admitted"];
    transcripts.iter().all(|bytes| {
        needles
            .iter()
            .all(|n| !bytes.windows(n.len()).any(|w| w == *n))
    })
}

fn spawn_tls_companion(
    name: &'static str,
    identity: &TlsIdentity,
    grant: RegistrationGrant,
) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tls::Server::new(&[identity.certificate()], identity.key()).unwrap();
    thread::spawn(move || {
        if let Ok(mut carried) = tunnel_listen(&listener, (&grant, Some(&server)), hung()) {
            let _ = writeln!(carried, "companion {name}");
            let _ = carried.read(&mut [0]);
        }
    });
    addr
}

#[test]
fn relayed_companions() {
    let dialer = Dialer::new(edge::client());
    let (relayed_a, unreached_a) = dialer.relayed(&companion("a")).unwrap();
    let (relayed_b, unreached_b) = dialer.relayed(&companion("b")).unwrap();

    let addr_a = spawn_tls_companion("a", &relayed_a.identity, relayed_a.grant.clone());
    let addr_b = spawn_tls_companion("b", &relayed_b.identity, relayed_b.grant.clone());

    let relay = relayed::relay(
        [(companion("a"), addr_a), (companion("b"), addr_b)]
            .into_iter()
            .collect(),
    );
    let port = edge::front(relay.address);

    let conn_a = connect_by(unreached_a.at(endpoint(port)), hung()).unwrap();
    let conn_b = connect_by(unreached_b.at(endpoint(port)), hung()).unwrap();
    assert_eq!(read_line(&conn_a), "companion a");
    assert_eq!(read_line(&conn_b), "companion b");
    drop((conn_a, conn_b));

    let transcript = relay.ended();
    assert!(transcript.to_companion.starts_with(&[0x16, 0x03]));
    assert!(unread(
        &[&transcript.to_companion, &transcript.to_gateway],
        &relayed_a.grant
    ));
    assert!(unread(
        &[&transcript.to_companion, &transcript.to_gateway],
        &relayed_b.grant
    ));
}

#[test]
fn relayed_rejections() {
    let dialer = Dialer::new(edge::client());

    // Wrong companion cert, rekeyed cert, edge CA cert for the companion's own name, and
    // cleartext MITM fail fast as InvalidData without leaking the grant.
    let target = companion(edge::OTHER_NAME);
    let (other, _) = dialer.relayed(&companion("other")).unwrap();
    let (rekeyed, _) = dialer.relayed(&target).unwrap();
    let wrong_addr = spawn_tls_companion("other", &other.identity, other.grant.clone());
    let rekeyed_addr = spawn_tls_companion("rekeyed", &rekeyed.identity, rekeyed.grant.clone());
    let edge_id_addr = {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = edge::other_server();
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = server.accept(stream, hung());
            }
        });
        addr
    };

    for bad_addr in [wrong_addr, rekeyed_addr, edge_id_addr] {
        let (relayed_victim, victim_unreached) = dialer.relayed(&target).unwrap();
        let bad_relay = relayed::relay([(target.clone(), bad_addr)].into_iter().collect());
        let bad_port = edge::front(bad_relay.address);
        let error = connect_by(victim_unreached.at(endpoint(bad_port)), hung()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        let tr = bad_relay.ended();
        assert!(unread(
            &[&tr.to_companion, &tr.to_gateway],
            &relayed_victim.grant
        ));
    }

    // Cleartext MITM relay that reads the route and speaks plain HTTP instead of TLS.
    let (relayed_mitm, mitm_unreached) = dialer.relayed(&companion("a")).unwrap();
    let mitm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mitm_port = edge::front(mitm_listener.local_addr().unwrap());
    let mitm = thread::spawn(move || {
        let (mut stream, _) = mitm_listener.accept().unwrap();
        assert_eq!(read_route(&mut stream).unwrap(), companion("a"));
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        let mut seen = Vec::new();
        let _ = stream.read_to_end(&mut seen);
        seen
    });
    let error = connect_by(mitm_unreached.at(endpoint(mitm_port)), hung()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(unread(&[&mitm.join().unwrap()], &relayed_mitm.grant));

    // Relay closing before companion TLS completes is retryable (`DialError::Again`).
    let (_, close_unreached) = dialer.relayed(&companion("a")).unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let closed_flag = Arc::clone(&closed);
    let close_port = edge::front_of(move |mut stream| {
        if read_route(&mut stream).is_ok() {
            drop(stream);
            closed_flag.store(true, Ordering::Release);
        }
    });
    let left = || (!closed.load(Ordering::Acquire)).then_some(HUNG);
    let unstopped = || false;
    let error = close_unreached
        .at(endpoint(close_port))
        .connect(Wait {
            left: &left,
            stopped: &unstopped,
        })
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    assert!(
        error
            .to_string()
            .contains("closed the connection before the TLS handshake with companion")
    );
}
