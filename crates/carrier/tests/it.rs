#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use carrier::attested::{GatewayAddress, Listener};
#[cfg(target_os = "linux")]
use carrier::socket::Poll;
use carrier::socket::Sockets;
use carrier::tunnel::{Dialer, listen as tunnel_listen, relay as tunnel_relay};
use schema::frame;
use schema::ir::{CompanionName, Name};
use schema::sandbox::{
    Admission, Endpoint, PROTOCOL_VERSION, PrivateDial, RegistrationGrant, SOCKET_NAME,
    TlsIdentity, read_grant,
};
use serde_json::json;
use stdx::Deadline;
use test_support::{HUNG, TestDir, edge, relayed};
use tls::streams::Watch as _;

fn hung() -> Deadline {
    Deadline::after(HUNG)
}

fn name(value: &str) -> Name {
    Name::try_from(value.to_owned()).unwrap()
}

fn companion(value: &str) -> CompanionName {
    CompanionName::try_from(value.to_owned()).unwrap()
}

fn endpoint(port: u16) -> Endpoint {
    Endpoint::new(edge::NAME.to_owned(), port).unwrap()
}

#[cfg(target_os = "linux")]
fn each_poll(check: impl Fn(Poll) -> io::Result<()>) -> io::Result<()> {
    check(Poll::new()?)?;
    match Poll::ring() {
        Ok(poll) => check(poll),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) =>
        {
            writeln!(io::stderr(), "io_uring is unavailable: {error}")
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_detached_session_keeps_its_connection_without_hangup_wakeups() -> io::Result<()> {
    each_poll(|mut poll| {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut peer = TcpStream::connect(listener.local_addr()?)?;
        poll.connect(1, listener.accept()?.0)?;
        peer.shutdown(Shutdown::Write)?;
        assert_eq!(poll.wait(HUNG)?, [1]);
        assert_eq!(poll.read(1, &mut [0])?, 0);
        let stream = poll.detach(1)?.unwrap();
        assert_eq!(poll.wait(Duration::ZERO)?, [] as [u64; 0]);
        (&stream).write_all(b"x")?;
        let mut byte = [0];
        peer.read_exact(&mut byte)?;
        assert_eq!(&byte, b"x");
        drop(peer);
        assert_eq!(poll.wait(Duration::ZERO)?, [] as [u64; 0]);
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn a_resumed_session_reads_the_bytes_that_arrived_while_it_was_paused() -> io::Result<()> {
    use stdx::reactor::Interest;

    each_poll(|mut poll| {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut peer = TcpStream::connect(listener.local_addr()?)?;
        poll.connect(1, listener.accept()?.0)?;
        for byte in [1, 2] {
            poll.pause(1)?;
            peer.write_all(&[byte])?;
            assert_eq!(poll.wait(Duration::ZERO)?, [] as [u64; 0]);
            poll.interest(1, Interest::Read)?;
            assert_eq!(poll.wait(HUNG)?, [1]);
            let mut read = [0];
            assert_eq!(poll.read(1, &mut read)?, 1);
            assert_eq!(read, [byte]);
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn closing_a_paused_session_releases_the_connection_unless_detached() -> io::Result<()> {
    each_poll(|mut poll| {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        for id in [1, 2] {
            let mut peer = TcpStream::connect(listener.local_addr()?)?;
            peer.set_read_timeout(Some(Duration::from_secs(1)))?;
            poll.connect(id, listener.accept()?.0)?;
            poll.pause(id)?;
            assert_eq!(poll.wait(Duration::ZERO)?, [] as [u64; 0]);
            let mut byte = [0];
            if id == 1 {
                poll.close(id)?;
            } else {
                let stream = poll.detach(id)?.unwrap();
                poll.close(id)?;
                (&stream).write_all(b"x")?;
                peer.read_exact(&mut byte)?;
                assert_eq!(&byte, b"x");
            }
            assert_eq!(peer.read(&mut byte)?, 0);
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn socket_poll_serves_another_peer_while_a_write_is_blocked() -> io::Result<()> {
    each_poll(blocked_writer)
}

#[cfg(target_os = "linux")]
fn blocked_writer(mut poll: Poll) -> io::Result<()> {
    use stdx::net::Socket as _;
    use stdx::reactor::Interest;

    let dir = TestDir::new();
    let sockets = Sockets::create(dir.path().join("sockets"))?;
    let (first, listener) = sockets.listen(&name("first"))?;
    let path = first.dir.join(SOCKET_NAME);
    poll.listen(1, listener)?;
    assert_eq!(poll.accept(1).unwrap_err().kind(), ErrorKind::WouldBlock);
    let stalled = carrier::socket::dial(&path)?;
    assert_eq!(poll.wait(Duration::ZERO)?, [1]);
    poll.accept(1)?;
    assert!(!path.try_exists()?);
    assert_eq!(
        poll.read(1, &mut [0]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    poll.interest(1, Interest::Write)?;
    assert_eq!(poll.wait(Duration::ZERO)?, [1]);
    loop {
        match poll.write(1, &[0; 4096]) {
            Ok(written) => assert!(written > 0, "no progress filling the send buffer"),
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    poll.interest(1, Interest::Both)?;

    let (second, listener) = sockets.listen(&name("second"))?;
    poll.listen(2, listener)?;
    let active = carrier::socket::dial(&second.dir.join(SOCKET_NAME))?;
    assert_eq!(poll.wait(Duration::ZERO)?, [2]);
    poll.accept(2)?;
    assert_eq!(active.try_write(b"a")?, 1);
    assert_eq!(poll.wait(Duration::ZERO)?, [2]);
    let mut byte = [0];
    assert_eq!(poll.read(2, &mut byte)?, 1);
    assert_eq!(&byte, b"a");
    assert_eq!(poll.write(2, b"b")?, 1);
    assert_eq!(active.try_read(&mut byte)?, 1);
    assert_eq!(&byte, b"b");

    assert_eq!(stalled.try_write(b"c")?, 1);
    assert_eq!(poll.wait(Duration::ZERO)?, [1]);
    assert_eq!(poll.read(1, &mut byte)?, 1);
    assert_eq!(&byte, b"c");
    poll.close(1)?;
    drop(active);
    assert_eq!(poll.wait(Duration::ZERO)?, [2]);
    assert_eq!(poll.read(2, &mut byte)?, 0);
    poll.close(2)?;
    assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn socket_poll_unlinks_rejected_and_cancelled_listeners() -> io::Result<()> {
    each_poll(cancelled_listener)
}

#[cfg(target_os = "linux")]
fn cancelled_listener(mut poll: Poll) -> io::Result<()> {
    let dir = TestDir::new();
    let sockets = Sockets::create(dir.path().join("sockets"))?;
    let (issued, listener) = sockets.listen(&name("issued"))?;
    poll.listen(1, listener)?;
    let (duplicate, listener) = sockets.listen(&name("duplicate"))?;
    assert_eq!(
        poll.listen(1, listener).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert!(!duplicate.dir.join(SOCKET_NAME).try_exists()?);
    let path = issued.dir.join(SOCKET_NAME);
    let _queued = carrier::socket::dial(&path)?;
    assert_eq!(poll.wait(Duration::ZERO)?, [1]);
    poll.close(1)?;
    assert!(!path.try_exists()?);
    assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn socket_poll_drains_a_burst_across_batches() -> io::Result<()> {
    each_poll(|mut poll| {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut peer = TcpStream::connect(listener.local_addr()?)?;
        let stream = listener.accept()?.0;
        // Keep the same byte readable on more descriptors than fit in two batches.
        let ids: Vec<_> = (0..513).collect();
        for &id in &ids {
            poll.connect(id, stream.try_clone()?)?;
        }
        peer.write_all(b"x")?;
        let by = hung();
        let mut seen = std::collections::BTreeSet::new();
        let mut closed = Vec::new();
        while closed.len() < ids.len() {
            let batch = poll.wait(by.remaining().unwrap())?;
            assert!(batch.len() <= 256);
            // Closing the first batch immediately could hide starvation of later IDs.
            if seen.len() < ids.len() {
                seen.extend(batch);
                continue;
            }
            for id in batch {
                poll.close(id)?;
                closed.push(id);
            }
        }
        assert!(seen.iter().eq(&ids));
        closed.sort_unstable();
        assert_eq!(closed, ids);
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn socket_poll_replaces_an_armed_watch_and_keeps_wakeups() -> io::Result<()> {
    use std::os::unix::net::UnixStream;

    use stdx::net::Socket as _;
    use stdx::reactor::Interest;

    each_poll(|mut poll| {
        let (wake, signal) = UnixStream::pair()?;
        poll.watch(u64::MAX, &wake)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut peer = TcpStream::connect(listener.local_addr()?)?;
        poll.connect(7, listener.accept()?.0)?;
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        poll.interest(7, Interest::Write)?;
        assert_eq!(poll.wait(HUNG)?, [7]);
        assert_eq!(poll.write(7, b"a")?, 1);
        let mut byte = [0];
        peer.read_exact(&mut byte)?;
        assert_eq!(&byte, b"a");
        poll.interest(7, Interest::Read)?;
        peer.write_all(b"b")?;
        assert_eq!(poll.wait(HUNG)?, [7]);
        assert_eq!(poll.read(7, &mut byte)?, 1);
        assert_eq!(&byte, b"b");
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());

        peer.write_all(b"c")?;
        poll.close(7)?;
        assert_eq!(signal.try_write(b"w")?, 1);
        assert_eq!(poll.wait(HUNG)?, [u64::MAX]);
        assert_eq!(wake.try_read(&mut byte)?, 1);
        assert_eq!(&byte, b"w");
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn external_sources_share_readiness_and_can_be_withdrawn() -> io::Result<()> {
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;

    use stdx::net::Socket as _;
    use stdx::reactor::Interest;

    each_poll(|mut poll| {
        let id = Poll::EXTERNAL.start;
        let (pipe, mut output) = io::pipe()?;
        let pipe = Rc::new(pipe);
        for invalid in [id - 1, Poll::EXTERNAL.end, u64::MAX] {
            let error = poll
                .observe(invalid, pipe.clone(), Interest::Read)
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        }
        poll.observe(id, pipe.clone(), Interest::Read)?;
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        output.write_all(b"x")?;
        assert_eq!(poll.wait(HUNG)?, [id]);
        let mut byte = [0];
        pipe.as_ref().read_exact(&mut byte)?;
        assert_eq!(&byte, b"x");
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());

        // The armed pipe can complete concurrently with its removal. Reusing
        // its token must never report the new socket ready for the old byte.
        output.write_all(b"y")?;
        poll.close(id)?;
        let mut pipe = Rc::try_unwrap(pipe).unwrap();
        let (stream, peer) = UnixStream::pair()?;
        let stream = Rc::new(stream);
        poll.observe(id, stream.clone(), Interest::Read)?;
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        poll.interest(id, Interest::Write)?;
        assert_eq!(poll.wait(HUNG)?, [id]);
        poll.interest(id, Interest::Read)?;
        assert_eq!(peer.try_write(b"z")?, 1);
        assert_eq!(poll.wait(HUNG)?, [id]);
        assert_eq!(stream.try_read(&mut byte)?, 1);
        assert_eq!(&byte, b"z");
        poll.close(id)?;
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        pipe.read_exact(&mut byte)?;
        assert_eq!(&byte, b"y");
        Ok(())
    })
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

#[cfg(target_os = "linux")]
#[test]
fn admission_preserves_the_hello_while_another_peer_stalls() -> io::Result<()> {
    each_poll(|mut poll| {
        let address = GatewayAddress::try_from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let listener = Listener::bind(&address)?;
        let mut admissions = listener.attach(&mut poll)?;
        let by = hung();
        let PrivateDial { gateway } = admissions.issue(1, by)?;
        let _ = admissions.issue(2, by)?;
        let checked = Arc::new(AtomicUsize::new(0));
        let seen = checked.clone();
        admissions.check(
            1,
            Box::new(move |_, _| {
                seen.fetch_add(1, Ordering::Relaxed);
                Err("not this sandbox".into())
            }),
        )?;
        let mut stalled = TcpStream::connect(gateway)?;
        stalled.write_all(&[0, 0])?;
        let mut peer = TcpStream::connect(gateway)?;
        peer.set_read_timeout(Some(HUNG))?;
        frame::write(&mut peer, &json!({ "version": PROTOCOL_VERSION }), b"proof")?;
        peer.write_all(b"hello")?;
        while checked.load(Ordering::Relaxed) == 0 {
            let mut events = poll.wait(admissions.timeout(by.remaining().unwrap()))?;
            assert!(admissions.advance(&mut poll, &mut events)?.is_empty());
        }
        admissions.check(
            2,
            Box::new(|proof, ip| {
                assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
                assert_eq!(proof.bytes(), b"proof");
                Ok(())
            }),
        )?;
        let met = loop {
            let mut events = poll.wait(admissions.timeout(by.remaining().unwrap()))?;
            if let Some(met) = admissions.advance(&mut poll, &mut events)?.pop() {
                break met;
            }
        };
        assert_eq!(met.id, 2);
        assert_eq!(checked.load(Ordering::Relaxed), 1);
        assert_eq!(
            schema::sandbox::read_admission(&mut peer)?,
            Some(Admission::Admitted)
        );
        poll.connect(met.id, met.stream?)?;
        let mut hello = [0; 5];
        let mut used = 0;
        while used < hello.len() {
            let mut events = poll.wait(by.remaining().unwrap())?;
            assert!(admissions.advance(&mut poll, &mut events)?.is_empty());
            if events.contains(&2) {
                used += poll.read(2, &mut hello[used..])?;
            }
        }
        assert_eq!(&hello, b"hello");
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn cancelling_an_admission_withdraws_its_selected_peer() -> io::Result<()> {
    each_poll(|mut poll| {
        let address = GatewayAddress::try_from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let listener = Listener::bind(&address)?;
        let mut admissions = listener.attach(&mut poll)?;
        let by = hung();
        let PrivateDial { gateway } = admissions.issue(1, by)?;
        let selected = Arc::new(AtomicBool::new(false));
        let seen = selected.clone();
        admissions.check(
            1,
            Box::new(move |_, _| {
                seen.store(true, Ordering::Relaxed);
                Ok(())
            }),
        )?;
        let mut peer = TcpStream::connect(gateway)?;
        peer.set_read_timeout(Some(HUNG))?;
        frame::write(&mut peer, &json!({ "version": PROTOCOL_VERSION }), b"proof")?;
        while !selected.load(Ordering::Relaxed) {
            let mut events = poll.wait(admissions.timeout(by.remaining().unwrap()))?;
            assert!(admissions.advance(&mut poll, &mut events)?.is_empty());
        }
        admissions.cancel(&mut poll, 1)?;
        assert!(schema::sandbox::read_admission(&mut peer)?.is_none());
        for stale in [1, 0] {
            assert_eq!(
                admissions.issue(stale, by).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
        let _ = admissions.issue(2, Deadline::after(Duration::ZERO))?;
        let mut events = poll.wait(admissions.timeout(HUNG))?;
        let expired = admissions.advance(&mut poll, &mut events)?.pop().unwrap();
        assert_eq!(expired.id, 2);
        assert_eq!(expired.stream.unwrap_err().kind(), ErrorKind::TimedOut);
        Ok(())
    })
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
        if let Ok(carried) = tunnel_listen(&listener, (&grant, Some(&server)), hung()) {
            let mut carried = &carried;
            let _ = writeln!(carried, "companion {name}");
            let _ = carried.read(&mut [0]);
        }
    });
    addr
}

fn claiming() -> io::Result<carrier::tunnel::Handshake> {
    use carrier::tunnel::{Action, Event};
    let (listening, target) = Dialer::new(edge::client()).issue()?;
    let now = Duration::ZERO;
    let mut dial = target.begin(endpoint(443), Duration::from_secs(90));
    assert!(matches!(
        dial.step(now, Event::Poll)?,
        Action::Connect { .. }
    ));
    let mut wire = Vec::new();
    let mut action = dial.step(now, Event::Secured)?;
    while let Action::Write(bytes) = action {
        wire.push(bytes[0]);
        action = dial.step(now, Event::Written(1))?;
    }
    assert!(matches!(action, Action::Read));
    let mut input = wire.as_slice();
    assert_eq!(read_grant(&mut input)?, Some(listening.grant));
    assert_eq!(input, [] as [u8; 0]);
    Ok(dial)
}

#[test]
fn admission_accepts_partial_frames_and_leaves_the_hello() -> io::Result<()> {
    use carrier::tunnel::{Action, Event};
    let mut dial = claiming()?;
    let now = Duration::ZERO;
    let mut admission = frame::encode(&Admission::Admitted, &[])?;
    let last = admission.pop().unwrap();
    for byte in admission {
        let mut input = &[byte][..];
        assert!(matches!(
            dial.step(now, Event::Received(&mut input))?,
            Action::Read
        ));
        assert_eq!(input, [] as [u8; 0]);
    }
    let mut joined = vec![last];
    let hello = frame::encode(&schema::sandbox::Hello { gpus: None }, &[])?;
    joined.extend_from_slice(&hello);
    let mut input = joined.as_slice();
    assert!(matches!(
        dial.step(now, Event::Received(&mut input))?,
        Action::Admitted
    ));
    assert_eq!(input, hello);
    Ok(())
}

#[test]
fn refusals_and_invalid_admissions_never_redial() -> io::Result<()> {
    use carrier::tunnel::Event;
    let refusal = Admission::Refused {
        message: "wrong sandbox".into(),
    };
    let mut body = frame::encode(&Admission::Admitted, b"x")?;
    body.pop();
    for bytes in [
        frame::encode(&refusal, &[])?,
        body,
        u32::MAX.to_be_bytes().to_vec(),
    ] {
        let mut dial = claiming()?;
        let mut input = bytes.as_slice();
        let error = dial
            .step(Duration::ZERO, Event::Received(&mut input))
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(dial.step(Duration::ZERO, Event::Poll).is_err());
    }
    Ok(())
}

#[test]
fn redial_drops_partial_admission_and_keeps_the_original_deadline() -> io::Result<()> {
    use carrier::tunnel::{Action, Event};
    let mut dial = claiming()?;
    let seconds = Duration::from_secs;
    let mut partial = &[0, 0][..];
    assert!(matches!(
        dial.step(seconds(1), Event::Received(&mut partial))?,
        Action::Read
    ));
    assert_eq!(partial, [] as [u8; 0]);
    assert!(
        matches!(dial.step(seconds(1), Event::Received(&mut partial))?,
        Action::Retry { at } if at == seconds(2))
    );
    assert!(matches!(
        dial.step(seconds(1), Event::Poll)?,
        Action::Retry { .. }
    ));
    assert!(matches!(dial.step(seconds(2), Event::Poll)?,
        Action::Connect { by, .. } if by == seconds(2) + schema::sandbox::PRESENTATION_TIMEOUT));
    let Action::Write(bytes) = dial.step(seconds(2), Event::Secured)? else {
        return Err(io::Error::other("the fresh dial did not send its grant"));
    };
    let n = bytes.len();
    assert!(matches!(
        dial.step(seconds(2), Event::Written(n))?,
        Action::Read
    ));
    let input = frame::encode(&Admission::Admitted, &[])?;
    assert!(matches!(
        dial.step(seconds(2), Event::Received(&mut input.as_slice()))?,
        Action::Admitted
    ));

    let mut expired = claiming()?;
    let by = expired.deadline();
    assert!(matches!(
        expired.step(by, Event::Poll)?,
        Action::Retry { .. }
    ));
    assert_eq!(
        expired.step(seconds(90), Event::Poll).err().unwrap().kind(),
        ErrorKind::TimedOut
    );
    assert_eq!(
        claiming()?
            .step(seconds(1), Event::Stopped)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::Other
    );
    Ok(())
}

#[test]
fn neither_tls_failure_releases_a_companion_grant() -> io::Result<()> {
    use carrier::tunnel::{Action, Event};
    for trust_relay in [false, true] {
        let (_, target) = Dialer::new(edge::client()).relayed(&companion("db"))?;
        let now = Duration::ZERO;
        let mut dial = target.begin(endpoint(443), HUNG);
        assert!(matches!(
            dial.step(now, Event::Poll)?,
            Action::Connect { .. }
        ));
        if trust_relay {
            let Action::Write(route) = dial.step(now, Event::Secured)? else {
                return Err(io::Error::other("expected only the route"));
            };
            assert_eq!(route, b"db\n");
            assert!(matches!(
                dial.step(now, Event::Written(3))?,
                Action::Secure { .. }
            ));
        }
        let failed = Event::Failed(ErrorKind::InvalidData.into());
        assert_eq!(
            dial.step(now, failed).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert!(dial.step(now, Event::Secured).is_err());
    }
    Ok(())
}

#[test]
fn stepped_companion_presents_its_grant_only_inside_nested_tls() -> io::Result<()> {
    use carrier::tunnel::{Action, Event};
    use stdx::net::Until;
    let (issued, target) = Dialer::new(edge::client()).relayed(&companion("db"))?;
    let address = spawn_tls_companion("db", &issued.identity, issued.grant.clone());
    let relay = relayed::relay([(companion("db"), address)].into());
    let port = edge::front(relay.address);
    let began = Instant::now();
    let mut dial = target.begin(endpoint(port), HUNG);
    let Action::Connect {
        endpoint,
        client,
        by,
    } = dial.step(began.elapsed(), Event::Poll)?
    else {
        return Err(io::Error::other("expected a dial"));
    };
    let until = Deadline::after(by.saturating_sub(began.elapsed()));
    let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, endpoint.port()))?;
    let outer = client.connect(socket, endpoint.host(), until)?;
    let mut action = dial.step(began.elapsed(), Event::Secured)?;
    while let Action::Write(bytes) = action {
        let n = Until::new(&outer, until).write(&bytes[..1])?;
        action = dial.step(began.elapsed(), Event::Written(n))?;
    }
    let Action::Secure { client, name } = action else {
        return Err(io::Error::other("missing companion handshake"));
    };
    assert_eq!(name, "db");
    let inner = client.connect_within(outer, name, until)?;
    let mut stream = Until::new(&inner, until);
    action = dial.step(began.elapsed(), Event::Secured)?;
    while let Action::Write(bytes) = action {
        let n = stream.write(bytes)?;
        action = dial.step(began.elapsed(), Event::Written(n))?;
    }
    while matches!(action, Action::Read) {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        action = dial.step(began.elapsed(), Event::Received(&mut byte.as_slice()))?;
    }
    assert!(matches!(action, Action::Admitted));
    let mut reply = [0; 13];
    stream.read_exact(&mut reply)?;
    assert_eq!(&reply, b"companion db\n");
    drop(inner);
    let transcript = relay.ended();
    assert!(unread(
        &[&transcript.to_companion, &transcript.to_gateway],
        &issued.grant
    ));
    Ok(())
}
