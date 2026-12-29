#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::io::{self, BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::thread;
use std::time::Duration;

use carrier::{Carried, Pending, Sockets, Wait};
use schema::ir::Name;
use schema::sandbox::{SOCKET_NAME, SocketDial};
use stdx::Deadline;
use test_support::{HUNG, TestDir};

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
            let mut stream = carrier::dial_socket(&socket).unwrap();
            writeln!(stream, "from a").unwrap();
        }
    });
    let carried = connect_by(pending, hung()).unwrap();
    assert_eq!(read_line(&carried), "from a");
    peer.join().unwrap();

    assert_eq!(
        carrier::dial_socket(&socket).unwrap_err().kind(),
        ErrorKind::NotFound
    );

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
