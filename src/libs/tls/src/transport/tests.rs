use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use stdx::Deadline;
use stdx::net::{wait_readable, wait_writable};
use stdx::reactor::{Interest, Poll};
use test_support::{HUNG, edge};

use super::{Client, Transport};
use crate::streams::{Destination, Dns, Streams};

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
    for client in [None, Some(Client::trusting(&edge::root())?), Some(bundled)] {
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
fn connection_deadlines_retire_only_the_expired_stream() -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let destination = Destination {
        host: "127.0.0.1",
        port: listener.local_addr()?.port(),
        client: None,
    };
    let mut poll = Poll::new()?;
    let secs = Duration::from_secs;
    let mut streams = Streams::new(10..12, Dns::default()).connect_timeout(secs(30));
    streams.open(&mut poll, 0, destination, secs(5), secs(90))?;
    streams.open(&mut poll, 1, destination, secs(5), secs(8))?;
    assert_eq!(streams.prepare(&mut poll, secs(5), HUNG)?, secs(3));
    let mut events = vec![9, 11];
    let ready = streams.advance(&mut poll, secs(8), &mut events)?;
    assert_eq!(events, [9]);
    assert_eq!(ready[&1].as_ref().unwrap_err().kind(), ErrorKind::TimedOut);
    assert_eq!(streams.prepare(&mut poll, secs(8), HUNG)?, secs(27));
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
    let client = Client::trusting(&edge::root())?;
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
    let mut silent = Transport::connect(
        address,
        Some((&Client::trusting(&edge::root())?, edge::NAME)),
    )?;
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
        (Client::trusting(&edge::root())?, "not-localhost.example"),
        (Client::trusting(&edge::root())?, "127.0.0.1"),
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
