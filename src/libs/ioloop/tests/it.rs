//! What every implementation of [`Io`] promises.

#![expect(
    clippy::panic,
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::io::ErrorKind::{self, PermissionDenied, Unsupported};
use std::io::Read as _;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::time::Duration;
use std::{io, thread};

use ioloop::sim::{Options, Sim};
use ioloop::{Done, Epoll, Io, Machine, Uring};
use rustix::process::{Pid, WaitId, WaitIdOptions};

const MILLISECOND: Duration = Duration::from_millis(1);

/// An implementation and what a test needs from outside it.
trait Bench: Io<Tag = u32> + Sized {
    fn bench() -> Self;

    /// Two ends that are connected to each other.
    fn pair(&mut self) -> [Self::Fd; 2];

    fn listener(&mut self) -> (Self::Fd, SocketAddr);
}

macro_rules! machine {
    ($io:ty) => {
        impl Bench for $io {
            fn bench() -> Self {
                Self::new().unwrap()
            }

            fn pair(&mut self) -> [Self::Fd; 2] {
                let (one, other) = UnixStream::pair().unwrap();
                [one, other].map(|end| self.adopt(OwnedFd::from(end)).unwrap())
            }

            fn listener(&mut self) -> (Self::Fd, SocketAddr) {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let address = listener.local_addr().unwrap();
                (self.adopt(listener.into()).unwrap(), address)
            }
        }
    };
}

machine!(Epoll<u32>);
machine!(Uring<u32>);

const CALM: Options = Options {
    latency: Duration::from_micros(100),
    breaks_per_mille: 0,
};

impl Bench for Sim<u32> {
    fn bench() -> Self {
        Self::new(1, CALM)
    }

    fn pair(&mut self) -> [Self::Fd; 2] {
        Self::pair()
    }

    fn listener(&mut self) -> (Self::Fd, SocketAddr) {
        let address = "10.0.0.1:80".parse().unwrap();
        (self.listen(address), address)
    }
}

/// Runs `test`, unless this machine refuses `io_uring`, as a container's seccomp profile or a
/// sysctl may.
#[expect(clippy::print_stderr, reason = "a skipped test says why")]
fn on_uring(test: fn()) {
    match Uring::<u32>::new() {
        Err(error) if matches!(error.kind(), PermissionDenied | Unsupported) => {
            eprintln!("skipped, as this machine refuses io_uring: {error}");
        }
        _ => test(),
    }
}

/// Runs each test on each implementation.
macro_rules! each {
    ($($name:ident,)*) => {
        mod epoll {
            $(#[test] fn $name() { super::$name::<super::Epoll<u32>>(); })*
        }
        mod uring {
            $(#[test] fn $name() { super::on_uring(super::$name::<super::Uring<u32>>); })*
        }
        mod sim {
            $(#[test] fn $name() { super::$name::<super::Sim<u32>>(); })*
        }
    };
}

each! {
    moves_all_of_a_large_transfer,
    reads_no_more_than_the_buffer_holds,
    times_out_in_order,
    lets_the_rest_through_a_flood,
    loses_nothing_to_a_cancel,
    cancels_what_waits,
    keeps_a_descriptor_busy_until_its_completion_is_taken,
    refuses_what_would_look_like_the_end,
    refuses_a_write_past_its_buffer,
    reads_and_writes_one_descriptor_at_once,
    keeps_a_dropped_descriptor_open_for_its_operation,
    fails_a_write_that_nobody_can_read,
    connects_and_accepts,
    says_that_nobody_listens,
    performs_many_operations_at_once,
    ends_with_operations_pending,
}

fn empty() -> Vec<u8> {
    Vec::with_capacity(4096)
}

/// What a read that completed read.
fn read<F>(done: Done<F>) -> io::Result<Vec<u8>> {
    match done {
        Done::Read { buffer, result } => result.map(|read| {
            assert_eq!(read, buffer.len(), "the test reads into empty buffers");
            buffer
        }),
        _ => panic!("expected a read to complete"),
    }
}

fn wrote<F>(done: Done<F>) -> io::Result<usize> {
    match done {
        Done::Wrote { result, .. } => result,
        _ => panic!("expected a write to complete"),
    }
}

fn canceled(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::CANCELED.raw_os_error())
}

/// Writes `sent` to `to` as operation 0 and reads all of it from `from` as operation 1, closing
/// each end once it is done.
fn carried<I: Bench>(io: &mut I, to: I::Fd, from: &I::Fd, sent: Vec<u8>) -> io::Result<Vec<u8>> {
    let (mut to, mut written, mut received) = (Some(to), 0, Vec::new());
    if let Some(to) = &to {
        io.write(0, to, sent, 0);
    }
    io.read(1, from, empty());
    while let Some((_, done)) = io.wait() {
        match done {
            Done::Wrote { buffer, result } => {
                written += result?;
                if written == buffer.len() {
                    to = None;
                }
                if let Some(to) = &to {
                    io.write(0, to, buffer, written);
                }
            }
            Done::Read { mut buffer, result } => {
                if result? > 0 {
                    received.append(&mut buffer);
                    io.read(1, from, buffer);
                }
            }
            _ => panic!("expected only the transfer to complete"),
        }
    }
    Ok(received)
}

fn sample(len: u32) -> Vec<u8> {
    (0..len)
        .map(|n| n.wrapping_mul(2_654_435_761).to_be_bytes()[0])
        .collect()
}

fn moves_all_of_a_large_transfer<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    let sent = sample(1_000_000);
    let received = carried(&mut io, one, &other, sent.clone()).unwrap();
    assert!(received == sent, "what arrived differs from what was sent");
}

fn reads_no_more_than_the_buffer_holds<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    io.write(0, &one, vec![7; 100], 0);
    wrote(io.wait().unwrap().1).unwrap();
    let buffer = Vec::with_capacity(10);
    let most = buffer.capacity();
    io.read(1, &other, buffer);
    let read = read(io.wait().unwrap().1).unwrap();
    assert!((1..=most).contains(&read.len()));
    assert_eq!(read.capacity(), most);
}

fn times_out_in_order<I: Bench>() {
    let mut io = I::bench();
    let start = io.now();
    for (tag, after) in [(3, 30), (1, 10), (2, 20), (0, 0)] {
        io.timeout(tag, start + after * MILLISECOND);
    }
    for tag in 0..4 {
        let (completed, done) = io.wait().unwrap();
        assert!(matches!(done, Done::Timeout(Ok(()))));
        assert_eq!(completed, tag);
        assert!(io.now() >= start + tag * 10 * MILLISECOND);
    }
    assert!(io.wait().is_none());
}

// A reader and a writer submit again as soon as each completes, so one of them is always ready.
// Neither may keep a timeout or another connection's read from completing.
fn lets_the_rest_through_a_flood<I: Bench>() {
    let mut io = I::bench();
    let [[one, other], [quiet, waits]] = [io.pair(), io.pair()];
    let start = io.now();
    io.timeout(2, start + 20 * MILLISECOND);
    io.read(3, &waits, empty());
    io.write(0, &one, vec![0; 1], 0);
    io.read(1, &other, empty());
    let (mut timed_out, mut arrived) = (false, false);
    while !(timed_out && arrived) {
        assert!(
            io.now() < start + 2000 * MILLISECOND,
            "the flood starves the rest"
        );
        match io.wait().unwrap() {
            (0, done) => {
                wrote(done).unwrap();
                io.write(0, &one, vec![0; 1], 0);
            }
            (1, done) => {
                read(done).unwrap();
                io.read(1, &other, empty());
            }
            (2, _) => {
                timed_out = true;
                io.write(4, &quiet, vec![1], 0);
            }
            (3, done) => {
                assert_eq!(read(done).unwrap(), [1]);
                arrived = true;
            }
            _ => {}
        }
    }
}

// Whether each read had read something when it was canceled is up to the implementation.
fn loses_nothing_to_a_cancel<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    let sent = sample(100);
    let (mut received, mut sending) = (Vec::new(), sent.iter());
    while received.len() < sent.len() {
        if let Some(&byte) = sending.next() {
            io.write(0, &one, vec![byte], 0);
            wrote(io.wait().unwrap().1).unwrap();
        }
        let op = io.read(1, &other, empty());
        io.cancel(op);
        io.cancel(op);
        match read(io.wait().unwrap().1) {
            Ok(read) => received.extend(read),
            Err(error) => assert!(canceled(&error)),
        }
        if sending.len() == 0 && received.len() < sent.len() {
            io.read(1, &other, empty());
            received.extend(read(io.wait().unwrap().1).unwrap());
        }
        assert!(io.wait().is_none(), "a canceled operation completed twice");
    }
    assert_eq!(received, sent);
}

fn cancels_what_waits<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    let (listener, _) = io.listener();
    let hour = io.now() + Duration::from_hours(1);
    let ops = [
        io.read(0, &other, Vec::with_capacity(77)),
        io.accept(1, &listener),
        io.timeout(2, hour),
    ];
    // One turn, so that the kernel has them all.
    let at = io.now() + MILLISECOND;
    io.timeout(3, at);
    assert_eq!(io.wait().unwrap().0, 3);
    for op in ops {
        io.cancel(op);
    }
    let mut seen = [false; 3];
    while let Some((tag, done)) = io.wait() {
        let error = match done {
            Done::Read { buffer, result } => {
                assert!(buffer.capacity() >= 77, "the buffer comes back");
                result.unwrap_err()
            }
            Done::Accepted(result) => result.map(drop).unwrap_err(),
            Done::Timeout(result) => result.unwrap_err(),
            _ => panic!("{tag} completed as something else"),
        };
        assert!(canceled(&error), "{error}");
        seen[tag as usize] = true;
    }
    assert_eq!(seen, [true; 3]);
    // What arrives after a cancel is there for the next read, and wakes nothing that is gone.
    io.write(4, &one, vec![5], 0);
    assert_eq!(io.wait().unwrap().0, 4);
    let at = io.now() + MILLISECOND;
    io.timeout(3, at);
    assert_eq!(io.wait().unwrap().0, 3);
    io.read(5, &other, empty());
    assert_eq!(read(io.wait().unwrap().1).unwrap(), [5]);
}

/// Checks that `misuse` panics, and that the loop it used can then be dropped.
fn refused<I: Bench + 'static>(misuse: fn(&mut I)) {
    let panicked = thread::spawn(move || misuse(&mut I::bench())).join();
    assert!(panicked.is_err(), "the misuse went unnoticed");
}

fn keeps_a_descriptor_busy_until_its_completion_is_taken<I: Bench + 'static>() {
    refused::<I>(|io| {
        let [_one, other] = io.pair();
        let op = io.read(0, &other, empty());
        io.cancel(op);
        io.read(1, &other, empty());
    });
    refused::<I>(|io| {
        let [one, _other] = io.pair();
        io.write(0, &one, vec![1], 0);
        io.write(1, &one, vec![1], 0);
    });
}

fn refuses_what_would_look_like_the_end<I: Bench + 'static>() {
    refused::<I>(|io| {
        let [_one, other] = io.pair();
        io.read(0, &other, Vec::new());
    });
}

fn refuses_a_write_past_its_buffer<I: Bench + 'static>() {
    refused::<I>(|io| {
        let [one, _other] = io.pair();
        io.write(0, &one, vec![1], 2);
    });
}

fn reads_and_writes_one_descriptor_at_once<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    io.read(0, &one, empty());
    // Until it fills, the other end takes what is written.
    let mut filled = 0;
    let probe = io.now() + 50 * MILLISECOND;
    io.timeout(9, probe);
    io.write(1, &one, vec![1; 4096], 0);
    loop {
        match io.wait().unwrap() {
            (1, done) => {
                filled += wrote(done).unwrap();
                io.write(1, &one, vec![1; 4096], 0);
            }
            (9, _) => break,
            (tag, _) => panic!("{tag} completed, though nothing was sent to it"),
        }
    }
    // Both now wait on `one`, and what the other end does lets both through.
    io.write(2, &other, b"answer".to_vec(), 0);
    let (mut answer, mut answered) = (Vec::new(), 0);
    let (mut drained, mut wrote_again) = (0, false);
    io.read(3, &other, empty());
    while answer != b"answer" || !wrote_again {
        match io.wait().unwrap() {
            (0, done) => {
                answer.extend(read(done).unwrap());
                if answer != b"answer" {
                    io.read(0, &one, empty());
                }
            }
            (1, done) => wrote_again = wrote(done).unwrap() > 0,
            (2, done) => {
                answered += wrote(done).unwrap();
                if answered < 6 {
                    io.write(2, &other, b"answer".to_vec(), answered);
                }
            }
            (3, done) => {
                drained += read(done).unwrap().len();
                if drained < filled {
                    io.read(3, &other, empty());
                }
            }
            (tag, _) => panic!("{tag} completed"),
        }
    }
}

fn keeps_a_dropped_descriptor_open_for_its_operation<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    io.read(0, &other, empty());
    drop(other);
    io.write(1, &one, vec![5], 0);
    for _ in 0..2 {
        match io.wait().unwrap() {
            (0, done) => assert_eq!(read(done).unwrap(), [5]),
            (_, done) => assert_eq!(wrote(done).unwrap(), 1),
        }
    }
    // The read was the last use of its end, which is closed now.
    io.read(0, &one, empty());
    assert_eq!(read(io.wait().unwrap().1).unwrap(), []);
}

fn fails_a_write_that_nobody_can_read<I: Bench>() {
    let mut io = I::bench();
    let [one, other] = io.pair();
    drop(other);
    let failed = (0..100).find_map(|_| {
        io.write(0, &one, vec![5], 0);
        wrote(io.wait().unwrap().1).err()
    });
    let kind = failed.unwrap().kind();
    assert!(matches!(
        kind,
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
    ));
}

fn connects_and_accepts<I: Bench>() {
    let mut io = I::bench();
    let (listener, address) = io.listener();
    let (mut near, mut far) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        io.accept(0, &listener);
        io.connect(1, address);
        for _ in 0..2 {
            match io.wait().unwrap().1 {
                Done::Accepted(end) => far.push(end.unwrap()),
                Done::Connected(end) => near.push(end.unwrap()),
                _ => panic!("expected a connection"),
            }
        }
    }
    for (near, far) in near.into_iter().zip(far) {
        let sent = sample(100_000);
        assert!(carried(&mut io, near, &far, sent.clone()).unwrap() == sent);
    }
}

fn says_that_nobody_listens<I: Bench>() {
    let mut io = I::bench();
    let (listener, address) = io.listener();
    drop(listener);
    io.connect(0, address);
    let Done::Connected(Err(error)) = io.wait().unwrap().1 else {
        panic!("expected the connect to fail")
    };
    assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
}

// More than one ring's entries, and more than one wait's events.
fn performs_many_operations_at_once<I: Bench>() {
    const PAIRS: u32 = 140;
    let mut io = I::bench();
    let pairs: Vec<_> = (0..PAIRS).map(|_| io.pair()).collect();
    for (n, [one, other]) in (0..PAIRS).zip(&pairs) {
        io.read(2 * n, one, empty());
        io.read(2 * n + 1, other, empty());
    }
    for (n, [one, other]) in (0..PAIRS).zip(&pairs) {
        io.write(1000, one, (2 * n + 1).to_be_bytes().to_vec(), 0);
        io.write(1000, other, (2 * n).to_be_bytes().to_vec(), 0);
    }
    let mut received = vec![Vec::new(); 2 * PAIRS as usize];
    let mut unsent = 0;
    while let Some((tag, done)) = io.wait() {
        if tag == 1000 {
            unsent += 4 - wrote(done).unwrap();
            continue;
        }
        let got = &mut received[tag as usize];
        got.extend(read(done).unwrap());
        // A simulated write may move only a part, whose rest this test never sends.
        assert!(tag.to_be_bytes().starts_with(got));
    }
    let arrived: usize = received.iter().map(Vec::len).sum();
    assert!(arrived + unsent <= 8 * PAIRS as usize && arrived >= 2 * PAIRS as usize);
}

fn ends_with_operations_pending<I: Bench>() {
    let mut io = I::bench();
    let pairs: Vec<_> = (0..20).map(|_| io.pair()).collect();
    let (listener, _) = io.listener();
    io.accept(0, &listener);
    for [one, other] in &pairs {
        io.read(0, one, empty());
        io.write(0, other, vec![1; 1_000_000], 0);
    }
    let at = io.now() + MILLISECOND;
    io.timeout(1, at);
    while io.wait().unwrap().0 != 1 {}
}

// The kernel reports the closing of a pipe's other end as no readiness to read or write.
fn sees_a_pipe_close<I: Machine<Tag = u32>>() {
    let mut io = I::new().unwrap();
    let (reader, writer) = io::pipe().unwrap();
    let [reader, writer] = [reader.into(), writer.into()].map(|end| io.adopt(end).unwrap());
    io.read(0, &reader, empty());
    let soon = |io: &mut I| {
        let at = io.now() + MILLISECOND;
        io.timeout(1, at);
        assert_eq!(
            io.wait().unwrap().0,
            1,
            "the pipe is open, and nothing is in it"
        );
    };
    soon(&mut io);
    drop(writer);
    assert_eq!(read(io.wait().unwrap().1).unwrap(), []);

    let (reader, writer) = io::pipe().unwrap();
    let writer = io.adopt(writer.into()).unwrap();
    let mut filled = false;
    while !filled {
        io.write(0, &writer, vec![0; 64 * 1024], 0);
        let at = io.now() + 20 * MILLISECOND;
        let timeout = io.timeout(1, at);
        filled = io.wait().unwrap().0 == 1;
        if !filled {
            io.cancel(timeout);
            assert_eq!(io.wait().unwrap().0, 1);
        }
    }
    drop(reader);
    let error = wrote(io.wait().unwrap().1).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::BrokenPipe);
}

#[test]
fn epoll_sees_a_pipe_close() {
    sees_a_pipe_close::<Epoll<u32>>();
}

#[test]
fn uring_sees_a_pipe_close() {
    on_uring(sees_a_pipe_close::<Uring<u32>>);
}

/// Checks that a dropped loop has no read left in the kernel, which would write to memory that is
/// free by then. Such a read would also hold its descriptor open.
fn leaves_no_read_behind<I: Machine<Tag = u32>>() {
    for _ in 0..50 {
        let mut io = I::new().unwrap();
        let (mut one, other) = UnixStream::pair().unwrap();
        let other = io.adopt(other.into()).unwrap();
        io.read(0, &other, empty());
        let at = io.now();
        io.timeout(1, at);
        assert_eq!(io.wait().unwrap().0, 1);
        drop((io, other));
        one.set_nonblocking(true).unwrap();
        assert_eq!(one.read(&mut [0]).unwrap(), 0, "the other end is closed");
    }
}

#[test]
fn epoll_leaves_no_read_behind() {
    leaves_no_read_behind::<Epoll<u32>>();
}

#[test]
fn uring_leaves_no_read_behind() {
    on_uring(leaves_no_read_behind::<Uring<u32>>);
}

#[test]
fn frees_a_descriptor_with_its_loop() {
    let mut io = Epoll::<u32>::new().unwrap();
    let [_one, other] = io.pair();
    io.read(0, &other, empty());
    drop(io);
    let mut io = Epoll::<u32>::new().unwrap();
    io.read(0, &other, empty());
}

/// Checks that `io` sees a child exit, and leaves it to be reaped.
fn sees_an_exit<I: Machine<Tag = u32>>() {
    let mut io = I::new().unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "the test needs a child of its own to wait for"
    )]
    let mut child = Command::new("sleep").arg("0.05").spawn().unwrap();
    let pid = Pid::from_child(&child);
    let started = io.now();
    io.timeout(0, started + Duration::from_secs(4));
    io.exited(1, pid);
    assert!(matches!(io.wait().unwrap(), (1, Done::Exited(Ok(())))));
    let peek = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    assert!(
        rustix::process::waitid(WaitId::Pid(pid), peek)
            .unwrap()
            .is_some()
    );
    // One that has already exited completes too.
    io.exited(2, pid);
    assert!(matches!(io.wait().unwrap(), (2, Done::Exited(Ok(())))));
    assert!(child.wait().unwrap().success());
}

#[test]
fn epoll_sees_an_exit() {
    sees_an_exit::<Epoll<u32>>();
}

#[test]
fn uring_sees_an_exit() {
    on_uring(sees_an_exit::<Uring<u32>>);
}

#[test]
fn sim_exits_a_child_on_its_clock() {
    let mut io = Sim::new(1, CALM);
    let child = Pid::from_raw(100).unwrap();
    let at = io.now() + Duration::from_hours(1);
    io.exits(child, at);
    io.exited(0, child);
    assert!(matches!(io.wait().unwrap(), (0, Done::Exited(Ok(())))));
    assert!((at..at + MILLISECOND).contains(&io.now()));
}

// Each seed splits and orders the same transfer in its own way, always the same one.
#[test]
fn sim_repeats_what_a_seed_decides() {
    let run = |seed| {
        let mut io = Sim::new(seed, CALM);
        let start = io.now();
        let [one, other] = Sim::<u32>::pair();
        let sent = sample(50_000);
        assert!(carried(&mut io, one, &other, sent.clone()).unwrap() == sent);
        io.now() - start
    };
    let took: Vec<_> = (0..20).map(run).collect();
    assert_eq!(took, (0..20).map(run).collect::<Vec<_>>());
    assert!(took.iter().any(|other| *other != took[0]));
}

#[test]
fn sim_breaks_connections() {
    let options = Options {
        breaks_per_mille: 100,
        ..CALM
    };
    let broken = (0..200).filter(|&seed| {
        let mut io = Sim::new(seed, options);
        let [one, other] = Sim::<u32>::pair();
        match carried(&mut io, one, &other, sample(1000)) {
            Ok(received) => {
                assert!(received == sample(1000));
                false
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::ConnectionReset);
                true
            }
        }
    });
    let broken = broken.count();
    assert!((1..200).contains(&broken), "{broken} of 200 broke");
}

// Only a transfer breaks a connection, so one that waits outlasts any amount of other activity.
#[test]
fn sim_leaves_a_quiet_connection_whole() {
    let options = Options {
        breaks_per_mille: 1000,
        ..CALM
    };
    let mut io = Sim::new(1, options);
    let [_one, other] = Sim::<u32>::pair();
    io.read(0, &other, empty());
    for _ in 0..1000 {
        let at = io.now() + MILLISECOND;
        io.timeout(1, at);
        assert_eq!(io.wait().unwrap().0, 1);
    }
}

// A cancel comes too late now and then, as on a machine, so a caller that throws away what a
// canceled read gives loses data here too.
#[test]
fn sim_cancels_too_late_for_some() {
    let too_late = (0..100).filter(|&seed| {
        let mut io = Sim::new(seed, CALM);
        let [one, other] = Sim::<u32>::pair();
        io.write(0, &one, vec![5], 0);
        assert_eq!(wrote(io.wait().unwrap().1).unwrap(), 1);
        let op = io.read(1, &other, empty());
        io.cancel(op);
        read(io.wait().unwrap().1).is_ok()
    });
    let too_late = too_late.count();
    assert!((10..90).contains(&too_late), "{too_late} of 100");
}

#[test]
fn sim_takes_time_to_deliver() {
    let mut io = Sim::new(1, CALM);
    let [one, other] = Sim::<u32>::pair();
    io.read(1, &other, empty());
    io.write(0, &one, vec![5], 0);
    assert_eq!(io.wait().unwrap().0, 0);
    let written = io.now();
    assert_eq!(io.wait().unwrap().0, 1);
    assert!(io.now() > written);
}

// What sent the bytes can't tell a clean end from one that left them unread.
#[test]
fn sim_may_reset_when_bytes_go_unread() {
    let reset = (0..100).filter(|&seed| {
        let mut io = Sim::new(seed, CALM);
        let [one, other] = Sim::<u32>::pair();
        io.write(0, &one, vec![5], 0);
        assert_eq!(wrote(io.wait().unwrap().1).unwrap(), 1);
        drop(other);
        io.read(1, &one, empty());
        match read(io.wait().unwrap().1) {
            Ok(read) => {
                assert_eq!(read, []);
                false
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::ConnectionReset);
                true
            }
        }
    });
    let reset = reset.count();
    assert!((10..90).contains(&reset), "{reset} of 100");
}

// A timeout and a read may complete in one turn, so canceling either can come too late.
#[test]
fn sim_completes_a_timeout_beside_a_read() {
    let together = (0..200).filter(|&seed| {
        let mut io = Sim::new(seed, CALM);
        let [one, other] = Sim::<u32>::pair();
        io.write(0, &one, vec![5], 0);
        assert_eq!(wrote(io.wait().unwrap().1).unwrap(), 1);
        io.read(1, &other, empty());
        let at = io.now() + Duration::from_micros(50);
        let timeout = io.timeout(2, at);
        if io.wait().unwrap().0 != 1 {
            return false;
        }
        io.cancel(timeout);
        matches!(io.wait().unwrap(), (2, Done::Timeout(Ok(()))))
    });
    let together = together.count();
    assert!((5..195).contains(&together), "{together} of 200");
}

#[test]
fn sim_cancels_once() {
    let mut io = Sim::new(1, CALM);
    let [_one, other] = Sim::<u32>::pair();
    let op = io.read(0, &other, empty());
    for _ in 0..1000 {
        io.cancel(op);
        let at = io.now() + Duration::from_micros(1);
        io.timeout(1, at);
        if io.wait().unwrap().0 == 0 {
            return;
        }
    }
    panic!("canceling again put off the end of the read");
}

// A network may take a write after the other end closed, and fails a later one in either way.
#[test]
fn sim_fails_a_write_as_a_network_does() {
    let mut seen = [false; 3];
    for seed in 0..100 {
        let mut io = Sim::new(seed, CALM);
        let [one, other] = Sim::<u32>::pair();
        drop(other);
        io.write(0, &one, vec![5], 0);
        let took = wrote(io.wait().unwrap().1);
        seen[match took.map_err(|error| error.kind()) {
            Ok(_) => 0,
            Err(ErrorKind::BrokenPipe) => 1,
            Err(ErrorKind::ConnectionReset) => 2,
            Err(kind) => panic!("{kind}"),
        }] = true;
    }
    assert_eq!(seen, [true; 3]);
}
