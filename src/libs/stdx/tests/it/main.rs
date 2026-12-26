#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::fs::File;
use std::io::Write as _;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::time::Duration;

use expect_test::expect;
use rustix::net::sockopt;
use stdx::Deadline;
use stdx::terminal::{Relay, Text};

#[test]
fn unix_deadlines_outside_the_clock_range() {
    assert_eq!(Deadline::at_unix(Duration::ZERO).remaining(), None);
    assert_eq!(
        Deadline::at_unix(Duration::MAX).remaining(),
        Some(Duration::MAX)
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "`test_support::TestDir` depends on stdx, so stdx's tests make their scratch with \
              `tempfile`"
)]
fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn tcp_options() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    stdx::net::set_options(&stream).unwrap();
    let read = [
        format!("nodelay {}", sockopt::tcp_nodelay(&stream).unwrap()),
        format!("keepalive {}", sockopt::socket_keepalive(&stream).unwrap()),
        format!("idle {:?}", sockopt::tcp_keepidle(&stream).unwrap()),
        format!("interval {:?}", sockopt::tcp_keepintvl(&stream).unwrap()),
        format!("probes {}", sockopt::tcp_keepcnt(&stream).unwrap()),
    ];
    expect!["nodelay true, keepalive true, idle 15s, interval 15s, probes 9"]
        .assert_eq(&read.join(", "));
}

#[test]
fn until_bounds_io_without_mutating_socket() {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;

    struct FatalTimedOut(UnixStream);
    impl AsFd for FatalTimedOut {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.0.as_fd()
        }
    }
    impl stdx::net::Socket for FatalTimedOut {
        fn try_read(&self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "fatal"))
        }
        fn try_write(&self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "fatal"))
        }
    }

    let (a, b) = UnixStream::pair().unwrap();
    let mut bounded_a = stdx::net::Until::new(&a, Deadline::after(Duration::from_secs(5)));
    let mut bounded_b = stdx::net::Until::new(&b, Deadline::after(Duration::from_secs(5)));
    bounded_a.write_all(b"hi").unwrap();
    let mut buf = [0; 2];
    bounded_b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hi");

    // Pre-existing non-blocking mode is preserved while Until still waits until its deadline.
    b.set_nonblocking(true).unwrap();
    let mut waiting = stdx::net::Until::new(&b, Deadline::after(Duration::from_millis(20)));
    let error = waiting.read(&mut [0; 1]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "timed out");
    assert_eq!(
        (&b).read(&mut [0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    // Until::write times out on a full send buffer while preserving O_NONBLOCK and socket timeouts.
    let mut stalled_write = stdx::net::Until::new(&b, Deadline::after(Duration::from_millis(20)));
    let chunk = [0u8; 16 << 10];
    let error = loop {
        if let Err(error) = stalled_write.write(&chunk) {
            break error;
        }
    };
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(
        (&b).write(&[0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(b.read_timeout().unwrap().is_none());
    assert!(b.write_timeout().unwrap().is_none());

    // An expired deadline fails even when bytes are already buffered.
    bounded_a.write_all(b"x").unwrap();
    let mut expired = stdx::net::Until::new(&b, Deadline::after(Duration::ZERO));
    assert_eq!(
        expired.read(&mut [0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );

    // Fatal socket `TimedOut` (e.g. TCP ETIMEDOUT) propagates immediately instead of retrying.
    let fatal = FatalTimedOut(a);
    let mut bounded = stdx::net::Until::new(&fatal, Deadline::after(Duration::from_secs(60)));
    assert_eq!(bounded.read(&mut [0; 1]).unwrap_err().to_string(), "fatal");
    assert_eq!(bounded.write(b"x").unwrap_err().to_string(), "fatal");
}

mod reactor {
    use std::io;
    use std::os::fd::AsFd as _;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use stdx::net::Socket as _;
    use stdx::reactor::{Interest, Poll};

    #[test]
    fn a_blocked_writer_can_still_receive() -> io::Result<()> {
        let (writer, peer) = UnixStream::pair()?;
        let (reader, sender) = UnixStream::pair()?;
        let mut sent = 0;
        loop {
            match writer.try_write(&[0; 4096]) {
                Ok(0) => panic!("no progress filling the send buffer"),
                Ok(n) => sent += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        let mut poll = Poll::new()?;
        poll.add(1, &writer, Interest::Write)?;
        poll.add(2, &reader, Interest::Read)?;
        assert_eq!(peer.try_write(b"a")?, 1);
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        assert_eq!(sender.try_write(b"b")?, 1);
        assert_eq!(poll.wait(Duration::MAX)?, [2]);
        assert_eq!(poll.wait(Duration::ZERO)?, [2]);
        assert_eq!(reader.try_read(&mut [0])?, 1);

        poll.interest(1, Interest::Both)?;
        assert_eq!(poll.wait(Duration::ZERO)?, [1]);
        assert_eq!(writer.try_read(&mut [0])?, 1);
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        while sent > 0 {
            let read = peer.try_read(&mut [0; 4096])?;
            assert!(read > 0);
            sent -= read;
        }
        assert_eq!(poll.wait(Duration::ZERO)?, [1]);
        assert_eq!(writer.try_write(b"c")?, 1);
        Ok(())
    }

    #[test]
    fn a_reused_descriptor_reports_only_its_new_token() -> io::Result<()> {
        let (old, sender) = UnixStream::pair()?;
        let slot = old.as_fd().try_clone_to_owned()?;
        let mut poll = Poll::new()?;
        poll.add(0, slot, Interest::Read)?;
        assert_eq!(sender.try_write(b"x")?, 1);
        assert_eq!(poll.wait(Duration::ZERO)?, [0]);
        let mut slot = poll.remove(0)?.unwrap();

        let (new, peer) = UnixStream::pair()?;
        rustix::io::dup2(&new, &mut slot)?;
        poll.add(u64::MAX, slot, Interest::Read)?;
        assert_eq!(poll.wait(Duration::ZERO)?, Vec::<u64>::new());
        drop(peer);
        assert_eq!(poll.wait(Duration::ZERO)?, [u64::MAX]);
        assert_eq!(new.try_read(&mut [0])?, 0);
        assert_eq!(old.try_read(&mut [0])?, 1);
        Ok(())
    }
}

#[test]
fn try_lock_contends_and_releases_on_interrupt() {
    let dir = scratch();
    let slot = dir.path().join("lock");
    let first = File::create(&slot).unwrap();
    assert!(stdx::slots::try_lock(&first, &slot, &|| false).unwrap());

    let second = File::open(&slot).unwrap();
    assert!(!stdx::slots::try_lock(&second, &slot, &|| false).unwrap());
    assert!(matches!(
        stdx::slots::try_lock(&second, &slot, &|| true),
        Err(stdx::WaitError::Interrupted)
    ));

    drop(first);
    assert!(matches!(
        stdx::slots::try_lock(&second, &slot, &|| true),
        Err(stdx::WaitError::Interrupted)
    ));
    // Interruption unlocked the newly acquired descriptor so another caller can lock it.
    let third = File::open(&slot).unwrap();
    assert!(stdx::slots::try_lock(&third, &slot, &|| false).unwrap());
}

#[test]
fn whole_files_get_the_contents_and_mode_asked_for() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = scratch();
    let path = dir.path().join("unit");
    let held = || {
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        (fs::read(&path).unwrap(), mode)
    };
    for (bytes, mode, replaced) in [
        (b"v1", 0o640, true),
        (b"v1", 0o640, false),
        (b"v2", 0o640, true),
        (b"v2", 0o600, true),
    ] {
        assert_eq!(stdx::whole::converge(&path, bytes, mode), Ok(replaced));
        assert_eq!(held(), (bytes.to_vec(), mode));
    }
    stdx::whole::replace(&path, b"v3", 0o644).unwrap();
    assert_eq!(held(), (b"v3".to_vec(), 0o644));
}

#[test]
fn escapes_text_for_a_terminal() {
    // A file's name that sets the window's title, moves to the line's start, reverses what
    // follows, and starts a style with the 8-bit CSI.
    let quoted = "a\u{1b}]0;title\u{7}\r\u{202e}b\nc\td\u{9b}1m\u{7f}";
    // Text that code styled, beside a screen cleared and a style that its end cuts.
    let styled = "\u{1b}[1;31merror:\u{1b}[0m \u{1b}[2J\u{1b}[31";
    let shown = [
        Text::escaped(quoted),
        Text::escaped("a line that ends with CRLF\r\nand one that returns\r"),
        Text::line(quoted),
        Text::styled(styled),
    ];
    let shown: Vec<String> = (shown.iter())
        .map(|text| format!("{:?}", text.as_str()))
        .collect();
    expect![[r#"
        "a\\u{1b}]0;title\\u{7}\\r\\u{202e}b\nc\td\\u{9b}1m\\u{7f}"
        "a line that ends with CRLF\r\nand one that returns\\r"
        "a\\u{1b}]0;title\\u{7}\\r\\u{202e}b\\nc\td\\u{9b}1m\\u{7f}"
        "\u{1b}[1;31merror:\u{1b}[0m \\u{1b}[2J\\u{1b}[31""#]]
    .assert_eq(&shown.join("\n"));
}

#[test]
fn relays_whole_characters() {
    let mut relayed = Vec::new();
    let mut relay = Relay::new(&mut relayed);
    // A character that two writes split, a style, a byte that starts no character, a CRLF that
    // two writes split, then a line that ends only with the relay's end.
    relay.write_all(b"\xe2\x9c").unwrap();
    relay.write_all(b"\x94 \x1b[31mred\xff\r").unwrap();
    relay.write_all(b"\n\x1b]0;title\x07half").unwrap();
    relay.end_line().unwrap();
    relay.end_line().unwrap();
    // A character that the relay's end cuts.
    relay.write_all(b"cut\xe2\x9c").unwrap();
    relay.end_line().unwrap();
    expect![[r#""✔ \\u{1b}[31mred�\r\n\\u{1b}]0;title\\u{7}half\ncut�\n""#]]
        .assert_eq(&format!("{:?}", String::from_utf8(relayed).unwrap()));
}
