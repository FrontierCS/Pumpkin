use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener};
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

fn respond(peer: &mut (impl Read + Write), request: &[u8]) -> io::Result<()> {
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
    for client in [None, Some(bundled)] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let secure = client.is_some();
        let transport = Transport::connect(
            listener.local_addr()?,
            client.as_ref().map(|client| (client, edge::NAME)),
        )?;
        let (socket, _) = listener.accept()?;
        let request = &request;
        thread::scope(|scope| {
            let mut socket = socket;
            let server = scope.spawn(move || {
                if secure {
                    let mut secured = edge::server().accept(socket)?;
                    respond(&mut secured, request)?;
                    secured.conn.send_close_notify();
                    secured.flush()
                } else {
                    respond(&mut socket, request)
                }
            });
            exchange(transport, secure, request)?;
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

#[test]
fn a_silent_tls_peer_leaves_the_caller_free_to_do_other_io() -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let mut silent = Transport::connect(
        address,
        Some((&Client::trusting_der([edge::root()])?, edge::NAME)),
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

    peer.shutdown(Shutdown::Write)?;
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
        (
            Client::trusting_der([edge::root()])?,
            "not-localhost.example",
        ),
        (Client::trusting_der([edge::root()])?, "127.0.0.1"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut transport = Transport::connect(listener.local_addr()?, Some((&client, name)))?;
        let (socket, _) = listener.accept()?;
        let by = Deadline::after(HUNG);
        let server = thread::spawn(move || edge::server().accept(socket));
        let error = ready(&mut transport, Interest::Write, by).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        drop(transport);
        assert!(server.join().unwrap().is_err());
    }
    Ok(())
}
