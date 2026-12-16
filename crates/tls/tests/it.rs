//! A TLS client's end and a server's, over the loopback, the server being the stand-in for a
//! provider's TLS edge (`test_support::edge`).

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use expect_test::{Expect, expect};
use stdx::Deadline;
use test_support::{HUNG, edge};
use tls::{Client, Stream};

#[derive(Clone, Copy)]
enum Peer {
    Server,
    /// The stand-in's server, through a middle that, once told, acts on what the server sends
    /// next as this says.
    Through(Middle),
    /// A peer that sends these bytes, then nothing, and keeps the connection open.
    Sends(&'static [u8]),
}

#[derive(Clone, Copy)]
enum Middle {
    Cuts,
    Corrupts,
}

/// The two ends of a TCP connection over the loopback, the dialing one first.
fn connected() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let opened = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (accepted, _) = listener.accept().unwrap();
    (opened, accepted)
}

/// Copies `from` to `to` until `from` ends; once `middle`'s receiver has a message, acts as its
/// [`Middle`] says on the next bytes instead, and ends.
fn copy(mut from: TcpStream, mut to: TcpStream, middle: Option<&(Middle, mpsc::Receiver<()>)>) {
    let mut chunk = vec![0; 64 << 10];
    loop {
        let read = from.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            let _ = to.shutdown(Shutdown::Write);
            return;
        }
        match middle {
            Some((Middle::Cuts, told)) if told.try_recv().is_ok() => {
                to.shutdown(Shutdown::Both).unwrap();
                return;
            }
            // An application-data record of TLS 1.3 that no key made.
            Some((Middle::Corrupts, told)) if told.try_recv().is_ok() => {
                to.write_all(b"\x17\x03\x03\x00\x13not the server's!!!")
                    .unwrap();
                return;
            }
            _ => to.write_all(&chunk[..read]).unwrap(),
        }
    }
}

/// Runs `client`'s end, for the server `name`, due within `within`, against `peer`, and compares
/// what `scenario` makes of the two ends' streams, given what tells the middle, if any, or each
/// end's outcome, with `expect`.
fn check(
    (client, name): (&Client, &str),
    peer: Peer,
    within: Duration,
    scenario: impl FnOnce(Stream, Stream, &dyn Fn()) -> Vec<String>,
    expect: &Expect,
) {
    let (client_end, server_end) = connected();
    let (client_end, server_end, tell) = match peer {
        Peer::Through(middle) => {
            let (to_middle, to_server) = connected();
            let (tell, told) = mpsc::channel();
            let (up, down) = (
                server_end.try_clone().unwrap(),
                to_middle.try_clone().unwrap(),
            );
            thread::spawn(move || copy(up, to_middle, None));
            thread::spawn(move || copy(down, server_end, Some(&(middle, told))));
            (client_end, to_server, Some(tell))
        }
        Peer::Server | Peer::Sends(_) => (client_end, server_end, None),
    };
    let shown = if let Peer::Sends(bytes) = peer {
        (&server_end).write_all(bytes).unwrap();
        let client = client.connect(client_end, name, Deadline::after(within));
        let client = client.map(drop).map_err(|e| e.to_string());
        vec![format!("client: {client:?}")]
    } else {
        let server =
            thread::spawn(move || edge::server().accept(server_end, Deadline::after(HUNG)));
        let client = client.connect(client_end, name, Deadline::after(within));
        let tell = || tell.as_ref().unwrap().send(()).unwrap();
        match (client, server.join().unwrap()) {
            (Ok(client), Ok(server)) => scenario(client, server, &tell),
            (client, server) => vec![
                format!("client: {:?}", client.map(drop).map_err(|e| e.to_string())),
                format!("server: {:?}", server.map(drop).map_err(|e| e.to_string())),
            ],
        }
    };
    expect.assert_eq(&shown.join("\n"));
}

// 8 MiB of a pattern: twice the 4 MiB under which `backpressure` expects a write to stall when
// the other end reads nothing.
fn pattern() -> Vec<u8> {
    (0..8u32 << 20).map(|i| (i % 251) as u8).collect()
}

/// Sends `bytes` from `from`, on a thread of its own, as `to` reads them on another: whether
/// they arrived intact.
fn sent(from: &Stream, to: &Stream, bytes: Vec<u8>) -> thread::JoinHandle<bool> {
    let (writer, reader) = (from.try_clone().unwrap(), to.try_clone().unwrap());
    thread::spawn(move || {
        let mut arrived = vec![0; bytes.len()];
        let writing = thread::spawn(move || (&writer).write_all(&bytes).map(|()| bytes));
        (&reader).read_exact(&mut arrived).unwrap();
        writing.join().unwrap().unwrap() == arrived
    })
}

#[test]
fn carries_both_ways() {
    check(
        (&edge::client(), edge::NAME),
        Peer::Server,
        HUNG,
        |client, server, _| {
            let (up, down) = (
                sent(&client, &server, pattern()),
                sent(&server, &client, pattern()),
            );
            let both = (up.join().unwrap(), down.join().unwrap());
            client.shutdown().unwrap();
            let ended = (&server).read_to_end(&mut Vec::new());
            let ended = ended.map_err(|error| error.to_string());
            vec![
                format!("both ways at once, intact: {both:?}"),
                format!("then the server's end reads: {ended:?}"),
            ]
        },
        &expect![[r#"
            both ways at once, intact: (true, true)
            then the server's end reads: Ok(0)"#]],
    );
}

#[test]
fn backpressure() {
    check(
        (&edge::client(), edge::NAME),
        Peer::Server,
        HUNG,
        |client, server, _| {
            let mut bounded =
                stdx::net::Until::new(&server, Deadline::after(Duration::from_millis(100)));
            let bytes = pattern();
            let mut written = 0;
            let stalled = loop {
                match bounded.write(&bytes[written..]) {
                    Ok(wrote) => written += wrote,
                    Err(error) => break Some(error.kind()),
                }
                if written == bytes.len() {
                    break None;
                }
            };
            drop(client);
            vec![format!(
                "stalled: {stalled:?}, under 4 MiB: {}",
                written < 4 << 20
            )]
        },
        &expect!["stalled: Some(TimedOut), under 4 MiB: true"],
    );
}

#[test]
fn broken_connections() {
    let broken = |client: Stream, server: Stream, tell: &dyn Fn()| {
        (&server).write_all(b"first").unwrap();
        let mut first = [0; 5];
        (&client).read_exact(&mut first).unwrap();
        tell();
        (&server).write_all(b"second").unwrap();
        let read = (&client).read_to_end(&mut Vec::new());
        let read = read.map_err(|error| (error.kind(), error.to_string()));
        let again = (&client).read(&mut [0; 8]).map_err(|error| error.kind());
        vec![
            format!("first: {}", String::from_utf8_lossy(&first)),
            format!("then: {read:?}"),
            format!("and again: {again:?}"),
        ]
    };
    let within = HUNG;
    for (middle, expect) in [
        (
            Middle::Cuts,
            expect![[r#"
            first: first
            then: Err((UnexpectedEof, "the peer's TCP connection ended without TLS's close_notify, as a connection cut short does: expected the peer to close it with one"))
            and again: Err(UnexpectedEof)"#]],
        ),
        (
            Middle::Corrupts,
            expect![[r#"
            first: first
            then: Err((InvalidData, "TLS failed: cannot decrypt peer's message"))
            and again: Err(InvalidData)"#]],
        ),
    ] {
        check(
            (&edge::client(), edge::NAME),
            Peer::Through(middle),
            within,
            broken,
            &expect,
        );
    }
}

fn unreached(_: Stream, _: Stream, _: &dyn Fn()) -> Vec<String> {
    unreachable!("the handshake was to fail")
}

#[test]
fn refused_servers() {
    let within = HUNG;
    check(
        (&edge::client(), "edge.example"),
        Peer::Server,
        within,
        unreached,
        &expect![[r#"
            client: Err("the TLS handshake failed: invalid peer certificate: certificate not valid for name \"edge.example\"; certificate is only valid for DnsName(\"localhost\"): expected TLS 1.3 from `edge.example`, with a certificate trusted for it")
            server: Err("the TLS handshake failed: received fatal alert: BadCertificate: expected a client's TLS 1.3")"#]],
    );
    check(
        (&edge::web_pki(), edge::NAME),
        Peer::Server,
        within,
        unreached,
        &expect![[r#"
            client: Err("the TLS handshake failed: invalid peer certificate: UnknownIssuer: expected TLS 1.3 from `localhost`, with a certificate trusted for it")
            server: Err("the TLS handshake failed: received fatal alert: UnknownCA: expected a client's TLS 1.3")"#]],
    );
    check(
        (&edge::client(), "127.0.0.1"),
        Peer::Sends(b""),
        within,
        unreached,
        &expect![[r#"
            client: Err("`127.0.0.1` is not a DNS name: give a server's")"#]],
    );
}

#[test]
fn refused_peers() {
    check(
        (&edge::client(), edge::NAME),
        Peer::Sends(b"{\"version\":1}\n"),
        HUNG,
        unreached,
        &expect![[
            r#"client: Err("the TLS handshake failed: received corrupt message of type InvalidContentType: expected TLS 1.3 from `localhost`, with a certificate trusted for it")"#
        ]],
    );
    check(
        (&edge::client(), edge::NAME),
        Peer::Sends(b""),
        Duration::from_millis(1),
        unreached,
        &expect![[
            r#"client: Err("the TLS handshake wasn't done by its deadline: expected TLS 1.3 from `localhost`, with a certificate trusted for it")"#
        ]],
    );
}

/// Runs `client`'s TLS for the server `name` within the TLS of the edge at `port`. Returns what
/// `scenario` says of its stream, or why it has none.
fn within(
    (client, name): (&Client, &str),
    port: u16,
    scenario: impl FnOnce(&Stream) -> String,
) -> String {
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let outer = edge::client().connect(tcp, edge::NAME, Deadline::after(HUNG));
    match client.connect_within(outer.unwrap(), name, Deadline::after(HUNG)) {
        Ok(stream) => scenario(&stream),
        Err(error) => format!("{:?}: {error}", error.kind()),
    }
}

/// Reads `expected`'s length from `stream`, and says what came, or why none did.
fn read(mut stream: &Stream, expected: &str) -> String {
    let mut bytes = vec![0; expected.len()];
    match stream.read_exact(&mut bytes) {
        Ok(()) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => format!("{:?}: {error}", error.kind()),
    }
}

#[test]
fn within_another_connection() {
    let (heard, server_heard) = mpsc::channel();
    // The server within answers, then says what the client sent before it closed.
    let answering = edge::front_of(move |stream| {
        let Ok(secured) = edge::other_server().accept(stream, Deadline::after(HUNG)) else {
            return;
        };
        (&secured).write_all(b"from within").unwrap();
        let mut sent = String::new();
        let read = (&secured).read_to_string(&mut sent).map(|_| sent);
        heard.send(read.map_err(|error| error.kind())).unwrap();
    });
    // It closes once the handshake's first bytes have come, so the client has sent them.
    let closing = edge::front_of(|mut stream| drop(stream.read(&mut [0])));
    // It cuts its TCP connection, below its TLS, once the client has what it sent.
    let cutting = edge::front_of(|stream| {
        let tcp = stream.try_clone().unwrap();
        let secured = edge::other_server().accept(stream, Deadline::after(HUNG));
        let secured = secured.unwrap();
        (&secured).write_all(b"first").unwrap();
        (&secured).read_exact(&mut [0]).unwrap();
        tcp.shutdown(Shutdown::Both).unwrap();
    });
    let named = (&edge::client(), edge::OTHER_NAME);
    let unopened = |_: &Stream| unreachable!("the handshake was to fail");
    let lines = [
        ("a server that the client trusts, by its name", {
            within(named, answering, |stream| {
                let read = read(stream, "from within");
                (&mut &*stream).write_all(b"to within").unwrap();
                stream.shutdown().unwrap();
                format!("{read}; the server read {:?}", server_heard.recv().unwrap())
            })
        }),
        ("a far end that closes in the handshake", {
            within(named, closing, unopened)
        }),
        ("a far end cut short once the stream is open", {
            within(named, cutting, |stream| {
                let first = read(stream, "first");
                (&mut &*stream).write_all(b"k").unwrap();
                format!("{first}; then {}", read(stream, "more"))
            })
        }),
    ];
    let lines = lines.map(|(case, outcome)| format!("{case}: {outcome}"));
    expect![[r#"
        a server that the client trusts, by its name: from within; the server read Ok("to within")
        a far end that closes in the handshake: UnexpectedEof: the TLS handshake failed: unexpected end of file: expected TLS 1.3 from `companion`, with a certificate trusted for it
        a far end cut short once the stream is open: first; then UnexpectedEof: the connection that carries this one ended without TLS's close_notify, as a connection cut short does: expected the peer to close it with one"#]].assert_eq(&lines.join("\n"));
}

mod transport {
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    use stdx::Deadline;
    use stdx::net::{wait_readable, wait_writable};
    use stdx::reactor::{Interest, Poll};
    use test_support::{HUNG, edge};
    use tls::streams::{Destination, Dns, Streams};
    use tls::{Client, Transport};

    fn ready(transport: &mut Transport, want: Interest, by: Deadline) -> io::Result<()> {
        loop {
            let left = by.remaining().ok_or(ErrorKind::TimedOut)?;
            match transport.interest(want) {
                Interest::Read if transport.readable() => return Ok(()),
                Interest::Read => wait_readable(&transport.socket(), left)?,
                Interest::Write | Interest::Both => wait_writable(&transport.socket(), left)?,
            }
            if transport.advance()? {
                return Ok(());
            }
        }
    }

    const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";

    fn respond(mut peer: impl Read + Write, request: &[u8]) -> io::Result<()> {
        let mut received = vec![0; request.len()];
        peer.read_exact(&mut received)?;
        assert_eq!(received, request);
        peer.write_all(RESPONSE)
    }

    fn exchange(mut transport: Transport, secure: bool, mut request: &[u8]) -> io::Result<()> {
        let by = Deadline::after(HUNG);
        assert_eq!(transport.interest(Interest::Read), Interest::Write);
        assert_eq!(
            transport.write(request).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        if secure {
            // The final handshake flight must leave room for the first plaintext write.
            ready(&mut transport, Interest::Write, by)?;
            assert_eq!(transport.write(&request[..1])?, 1);
            request = &request[1..];
        }
        while !request.is_empty() {
            ready(&mut transport, Interest::Write, by)?;
            match transport.write(request) {
                Ok(n) => {
                    assert!(n > 0);
                    if secure {
                        assert!(n <= 16 * 1024);
                        assert_eq!(transport.interest(Interest::Read), Interest::Both);
                        assert_eq!(
                            transport.write(b"x").unwrap_err().kind(),
                            ErrorKind::WouldBlock
                        );
                    }
                    request = &request[n..];
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        let mut response = Vec::new();
        let mut byte = [0];
        loop {
            ready(&mut transport, Interest::Read, by)?;
            match transport.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => response.push(byte[0]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        assert_eq!(response, RESPONSE);
        Ok(())
    }

    #[test]
    fn http_and_https_on_readiness() -> io::Result<()> {
        let mut request =
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 32768\r\n\r\n".to_vec();
        request.resize(request.len() + 32768, b'a');
        let bundled = Client::trusting_der([Vec::new(), edge::root()])?;
        for client in [None, Some(edge::client()), Some(bundled)] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let secure = client.is_some();
            let transport = Transport::connect(
                listener.local_addr()?,
                client.as_ref().map(|client| (client, edge::NAME)),
            )?;
            let (socket, _) = listener.accept()?;
            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    if secure {
                        respond(
                            edge::server().accept(socket, Deadline::after(HUNG))?,
                            &request,
                        )
                    } else {
                        respond(socket, &request)
                    }
                });
                exchange(transport, secure, &request)?;
                server.join().unwrap()
            })?;
        }
        Ok(())
    }

    #[test]
    fn resolver_errors_stay_with_hostnames() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let destination = Destination {
            host: "localhost",
            port: listener.local_addr()?.port(),
            client: None,
        };
        let error = io::Error::new(ErrorKind::InvalidData, "/etc/hosts exceeds 1 MiB");
        let dns = Err(error);
        let mut poll = Poll::epoll()?;
        for _ in 0..2 {
            let mut streams = Streams::new(0..1, Dns::Snapshot(&dns));
            let setup = streams.check_resolver().unwrap_err();
            assert_eq!(setup.kind(), ErrorKind::InvalidData);
            let failed = streams
                .open(&mut poll, 0, destination, Duration::ZERO, HUNG)
                .unwrap_err();
            assert_eq!(failed.kind(), ErrorKind::InvalidData);
            assert_eq!(failed.to_string(), "/etc/hosts exceeds 1 MiB");
            let literal = Destination {
                host: "127.0.0.1",
                ..destination
            };
            streams.open(&mut poll, 0, literal, Duration::ZERO, HUNG)?;
            let mut events = poll.wait(HUNG)?;
            let ready = streams.advance(&mut poll, Duration::ZERO, &mut events)?;
            assert!(ready[&0].is_ok());
            streams.close(&mut poll, 0)?;
        }
        Ok(())
    }

    #[test]
    fn connection_deadlines_retire_only_the_expired_stream() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let destination = Destination {
            host: "127.0.0.1",
            port: listener.local_addr()?.port(),
            client: None,
        };
        let mut poll = Poll::epoll()?;
        let secs = Duration::from_secs;
        let mut streams = Streams::new(10..12, Dns::System).connect_timeout(secs(30));
        streams.open(&mut poll, 0, destination, secs(5), secs(90))?;
        streams.open(&mut poll, 1, destination, secs(5), secs(8))?;
        assert_eq!(streams.prepare(&mut poll, secs(5), HUNG)?, secs(3));
        let mut events = vec![9, 11];
        let ready = streams.advance(&mut poll, secs(8), &mut events)?;
        assert_eq!(events, [9]);
        assert_eq!(ready[&1].as_ref().unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(poll.get(11).is_none());
        assert_eq!(streams.prepare(&mut poll, secs(8), HUNG)?, secs(27));
        streams.close(&mut poll, 0)?;
        assert!(poll.get(10).is_none() && streams.is_empty());
        Ok(())
    }

    fn nested(mut serve: impl FnMut(TcpStream) + Send + 'static) -> io::Result<Transport> {
        const ROUTE: &[u8] = b"companion\n";
        let port = edge::front_of(move |mut socket| {
            let mut route = [0; ROUTE.len()];
            socket.read_exact(&mut route).unwrap();
            assert_eq!(route, ROUTE);
            serve(socket);
        });
        let address = (Ipv4Addr::LOCALHOST, port).into();
        let client = edge::client();
        let mut transport = Transport::connect(address, Some((&client, edge::NAME)))?;
        ready(&mut transport, Interest::Write, Deadline::after(HUNG))?;
        assert_eq!(transport.write(ROUTE)?, ROUTE.len());
        // The last route record has not yet reached the socket.
        transport.secure(&client, edge::OTHER_NAME)?;
        Ok(transport)
    }

    #[test]
    fn nested_handshake_follows_the_route_and_carries_multiple_records() -> io::Result<()> {
        let request = vec![b'x'; 65_536];
        let expected = request.clone();
        let transport = nested(move |socket| {
            let stream = edge::other_server()
                .accept(socket, Deadline::after(HUNG))
                .unwrap();
            respond(stream, &expected).unwrap();
        })?;
        exchange(transport, true, &request)
    }

    #[test]
    fn buffered_handshake_bytes_need_no_further_socket_event() -> io::Result<()> {
        let mut transport = nested(|mut socket| {
            socket.read_exact(&mut [0]).unwrap();
            // A 12 KiB handshake record fits in one outer record. Its
            // contents are invalid, and the peer sends nothing else.
            let mut record = vec![0; 5 + 12 * 1024];
            record[..5].copy_from_slice(b"\x16\x03\x03\x30\x00");
            socket.write_all(&record).unwrap();
            let _ = io::copy(&mut socket, &mut io::sink());
        })?;
        let error = ready(&mut transport, Interest::Write, Deadline::after(HUNG)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        Ok(())
    }

    #[test]
    fn outer_certificate_cannot_authenticate_the_inner_peer() -> io::Result<()> {
        let mut transport = nested(|socket| {
            let _ = edge::server().accept(socket, Deadline::after(HUNG));
        })?;
        let by = Deadline::after(HUNG);
        let failed = ready(&mut transport, Interest::Write, by).unwrap_err();
        assert_eq!(failed.kind(), ErrorKind::InvalidData);
        assert_eq!(
            transport.write(b"grant").unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        Ok(())
    }

    #[test]
    fn closing_the_outer_connection_truncates_the_inner_one() -> io::Result<()> {
        let mut handshake = nested(|mut socket| {
            socket.read_exact(&mut [0]).unwrap();
        })?;
        let by = Deadline::after(HUNG);
        let failed = ready(&mut handshake, Interest::Write, by).unwrap_err();
        assert_eq!(failed.kind(), ErrorKind::UnexpectedEof);

        let mut open = nested(move |socket| {
            let cut = socket.try_clone().unwrap();
            let mut stream = edge::other_server().accept(socket, by).unwrap();
            stream.read_exact(&mut [0]).unwrap();
            cut.shutdown(Shutdown::Both).unwrap();
        })?;
        ready(&mut open, Interest::Write, by)?;
        assert_eq!(open.write(b"x")?, 1);
        loop {
            ready(&mut open, Interest::Read, by)?;
            match open.read(&mut [0]).unwrap_err().kind() {
                ErrorKind::WouldBlock => {}
                ErrorKind::UnexpectedEof => return Ok(()),
                kind => return Err(kind.into()),
            }
        }
    }

    #[test]
    fn a_silent_tls_peer_leaves_the_caller_free_to_do_other_io() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let mut silent = Transport::connect(address, Some((&edge::client(), edge::NAME)))?;
        let (peer, _) = listener.accept()?;
        let by = Deadline::after(HUNG);
        while silent.interest(Interest::Write) == Interest::Write {
            wait_writable(&silent.socket(), by.remaining().ok_or(ErrorKind::TimedOut)?)?;
            assert!(!silent.advance()?);
        }
        assert_eq!(silent.interest(Interest::Write), Interest::Read);
        assert_eq!(
            silent.write(b"secret").unwrap_err().kind(),
            ErrorKind::WouldBlock
        );

        let mut active = Transport::connect(address, None)?;
        let (mut reader, _) = listener.accept()?;
        ready(&mut active, Interest::Write, Deadline::after(HUNG))?;
        assert_eq!(active.write(b"x")?, 1);
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        assert_eq!(&byte, b"x");

        peer.shutdown(std::net::Shutdown::Write)?;
        wait_readable(&silent.socket(), HUNG)?;
        assert_eq!(
            silent.advance().unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
        Ok(())
    }

    #[test]
    fn rejects_untrusted_roots_and_mismatched_names_before_upload() -> io::Result<()> {
        assert!(Client::trusting_der([]).is_err());
        assert!(Client::trusting_der([vec![0]]).is_err());
        for (client, name) in [
            (Client::web_pki(), edge::NAME),
            (edge::client(), "not-localhost.example"),
            (edge::client(), "127.0.0.1"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let mut transport = Transport::connect(listener.local_addr()?, Some((&client, name)))?;
            let (socket, _) = listener.accept()?;
            let by = Deadline::after(HUNG);
            let server = thread::spawn(move || edge::server().accept(socket, by));
            let error = ready(&mut transport, Interest::Write, by).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            drop(transport);
            assert!(server.join().unwrap().is_err());
        }
        Ok(())
    }
}
