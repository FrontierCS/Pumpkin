use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;

use rustix::net::sockopt;
use sandboxd::control::Control;
use schema::frame::{self, MAX_BODY_BYTES};
use schema::ir::{AbsolutePath, Argv, Env};
use schema::sandbox::op::{OpCall, OpReply};
use schema::sandbox::{ExitStatus, FromSandbox, Launch, MAX_MODEL_REQUESTS_IN_FLIGHT, ToSandbox};
use stdx::Deadline;
use stdx::net::Until;
use stdx::reactor::Poll;
use test_support::{HUNG, TestDir};

use super::{Device, Linux, poller};

const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";

#[test]
fn a_slow_reader_keeps_its_slot_without_holding_up_other_clients() -> io::Result<()> {
    assert!(!crate::sys::gets_orphans()?);
    exercise(poller(true, || {
        panic!("explicit epoll attempted ring setup")
    })?)?;
    let mut tried = false;
    let fallback = poller(false, || {
        tried = true;
        Err(io::ErrorKind::PermissionDenied.into())
    })?;
    assert!(tried);
    exercise(fallback)?;
    match Poll::ring() {
        Ok(ring) => exercise(poller(false, || Ok(ring))?),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            ) =>
        {
            writeln!(io::stderr(), "io_uring is unavailable: {error}")
        }
        Err(error) => Err(error),
    }
}

fn exercise(poll: Poll<Device>) -> io::Result<()> {
    let dir = TestDir::new();
    let socket = dir.path().join("gateway");
    let listener = UnixListener::bind(&socket)?;
    let daemon = carrier::socket::dial(&socket)?;
    let mut gateway = listener.accept()?.0;
    queue_collection(&mut gateway, dir.path())?;
    let path = dir.path().join("ops");
    let ops = UnixListener::bind(&path)?;
    let model = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    // A full frame must outgrow both socket buffers, even on the loopback.
    sockopt::set_socket_send_buffer_size(&model, 128 * 1024)?;
    let address = model.local_addr()?;
    thread::scope(|scope| {
        let peer = scope.spawn(move || drive(&gateway, address, &path));
        Linux::new(daemon, Some(ops), Some(model), poll)?.run()?;
        peer.join().unwrap()
    })
}

fn drive(gateway: &UnixStream, address: SocketAddr, path: &Path) -> io::Result<()> {
    let by = Deadline::after(HUNG);
    let mut wire = Until::new(gateway, by);
    check_collection(&mut wire)?;
    let mut clients = Vec::new();
    for _ in 0..MAX_MODEL_REQUESTS_IN_FLIGHT {
        let client = connect(address)?;
        let Some((
            FromSandbox::ModelRequest {
                request, size: 0, ..
            },
            body,
        )) = frame::read(&mut wire)?
        else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        assert_eq!(body, b"");
        let head = ToSandbox::ModelResponse {
            request,
            status: 200,
            headers: vec![("Content-Length".into(), "42".into())],
        };
        frame::write(&mut wire, &head, &[])?;
        clients.push((request, client));
    }
    let (request, slow) = clients.pop().unwrap();
    let data = (0..=255).collect::<Vec<_>>().repeat(MAX_BODY_BYTES / 256);
    frame::write(&mut wire, &ToSandbox::ModelData { request }, &data)?;
    end(&mut wire, request, false)?;

    command(&mut wire, path)?;
    control(&mut wire, path, by)?;
    assert!(response(&connect(address)?, by)?.starts_with(b"HTTP/1.1 503 "));

    for cut in [false, true] {
        let (request, client) = clients.pop().unwrap();
        frame::write(&mut wire, &ToSandbox::ModelData { request }, b"abc")?;
        end(&mut wire, request, cut)?;
        let tail = if cut { &b""[..] } else { b"0\r\n\r\n" };
        assert_eq!(
            response(&client, by)?,
            [HEAD, b"3\r\nabc\r\n", tail].concat()
        );
    }

    let complete = [HEAD, b"100000\r\n", &data, b"\r\n0\r\n\r\n"].concat();
    let resumed = response(&slow, by)?;
    assert_eq!(resumed.len(), complete.len());
    assert_eq!(resumed, complete);

    let (request, blocked) = clients.pop().unwrap();
    for _ in 0..5 {
        frame::write(&mut wire, &ToSandbox::ModelData { request }, &data)?;
    }
    end(&mut wire, request, false)?;
    control(&mut wire, path, by)?;
    let interrupted = response(&blocked, by)?;
    assert!(interrupted.starts_with(HEAD));
    assert!(interrupted.len() < data.len());
    assert!(complete.starts_with(&interrupted));

    let (request, left) = clients.pop().unwrap();
    drop(left);
    frame::write(&mut wire, &ToSandbox::ModelData { request }, b"gone")?;
    end(&mut wire, request, false)?;
    control(&mut wire, path, by)?;
    gateway.shutdown(Shutdown::Write)?;
    for (_, pending) in clients {
        assert_eq!(response(&pending, by)?, HEAD);
    }
    Ok(())
}

fn end(wire: &mut Until<'_, UnixStream>, request: u32, cut: bool) -> io::Result<()> {
    frame::write(wire, &ToSandbox::ModelEnd { request, cut }, &[])
}

fn connect(address: SocketAddr) -> io::Result<TcpStream> {
    let mut client = TcpStream::connect(address)?;
    sockopt::set_socket_recv_buffer_size(&client, 128 * 1024)?;
    client.write_all(b"GET / HTTP/1.1\r\n\r\n")?;
    client.shutdown(Shutdown::Write)?;
    Ok(client)
}

fn response(client: &TcpStream, by: Deadline) -> io::Result<Vec<u8>> {
    let mut response = Vec::new();
    Until::new(client, by).read_to_end(&mut response)?;
    Ok(response)
}

fn command(wire: &mut Until<'_, UnixStream>, path: &Path) -> io::Result<()> {
    let launch = Launch {
        argv: Argv::try_from(vec!["/bin/true".to_owned()]).unwrap(),
        env: Env::default(),
        cwd: AbsolutePath::root(),
        stdin: None,
        stdout: AbsolutePath::try_from(path.with_file_name("stdout").display().to_string())
            .unwrap(),
        stderr: AbsolutePath::try_from(path.with_file_name("stderr").display().to_string())
            .unwrap(),
    };
    let stream = 4;
    frame::write(wire, &ToSandbox::Start { stream, launch }, &[])?;
    for message in [
        FromSandbox::Done { stream },
        FromSandbox::Exited {
            stream,
            status: ExitStatus::Code(0),
        },
    ] {
        assert_eq!(frame::read(wire)?, Some((message, vec![])));
    }
    Ok(())
}

fn control(wire: &mut Until<'_, UnixStream>, path: &Path, by: Deadline) -> io::Result<()> {
    let caller = UnixStream::connect(path)?;
    let mut local = Until::new(&caller, by);
    frame::write(&mut local, &Control::Op(OpCall::Ops), &[])?;
    let Some((
        FromSandbox::Op {
            op,
            call: OpCall::Ops,
            size: 0,
        },
        body,
    )) = frame::read(wire)?
    else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    assert_eq!(body, b"");
    let mut cancelled = UnixStream::connect(path)?;
    frame::write(&mut cancelled, &Control::Op(OpCall::Status { job: 9 }), &[])?;
    drop(cancelled);
    let reply = OpReply::refused("closed".into());
    frame::write(
        wire,
        &ToSandbox::OpReply {
            op,
            reply: reply.clone(),
        },
        &[],
    )?;
    assert_eq!(
        frame::read(&mut local)?,
        Some((Ok::<_, String>(reply), vec![]))
    );
    Ok(())
}

// Queue the requests before the first poll. A full listing in one turn
// would send an entry before the session had a chance to process Kill.
fn queue_collection(gateway: &mut UnixStream, dir: &Path) -> io::Result<()> {
    let tree = dir.join("tree");
    std::fs::create_dir(&tree)?;
    for n in 0..128 {
        std::fs::write(tree.join(n.to_string()), [])?;
    }
    let path = AbsolutePath::try_from(tree.display().to_string()).unwrap();
    frame::write(
        gateway,
        &ToSandbox::Collect {
            stream: 1,
            path: path.clone(),
        },
        &[],
    )?;
    frame::write(gateway, &ToSandbox::CancelCollect { stream: 1 }, &[])?;
    frame::write(gateway, &ToSandbox::Collect { stream: 2, path }, &[])?;
    frame::write(
        gateway,
        &ToSandbox::Kill {
            stream: 3,
            command: 3,
        },
        &[],
    )
}

fn check_collection(wire: &mut Until<'_, UnixStream>) -> io::Result<()> {
    assert_eq!(
        frame::read(wire)?,
        Some((FromSandbox::Done { stream: 3 }, vec![]))
    );
    for _ in 0..128 {
        assert!(
            matches!(frame::read(wire)?, Some((FromSandbox::Entry { stream: 2, .. }, body)) if body.is_empty())
        );
    }
    assert_eq!(
        frame::read(wire)?,
        Some((FromSandbox::End { stream: 2 }, vec![]))
    );
    Ok(())
}
