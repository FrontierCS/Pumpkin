use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::process::Output;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustix::process::{Pid, WaitOptions, set_child_subreaper, waitpid};
use stdx::process::{Channel, Environment, Failure, Running, Started, command};
use stdx::reactor::Poll;

use super::{assert_process_gone, scratch, wait_for_pid};

const BY: Duration = Duration::from_secs(5);

fn drive(
    poll: &mut Poll<Rc<dyn AsFd>>,
    mut running: Running,
    start: Duration,
) -> Result<Output, Failure> {
    let mut registered = BTreeSet::new();
    let began = Instant::now();
    let now = || start + began.elapsed();
    loop {
        let result = running.step(now);
        let mut live = BTreeSet::new();
        for source in running.sources() {
            assert!(live.insert(source.channel));
            if !registered.contains(&source.channel) {
                poll.add(source.channel as u64, source.fd, source.interest)
                    .unwrap();
            }
        }
        for channel in registered.difference(&live) {
            assert!(poll.remove(*channel as u64).unwrap().is_some());
        }
        registered = live;
        if let Some(result) = result {
            assert_eq!(registered, BTreeSet::new());
            assert_eq!(running.deadline(), None);
            return result;
        }
        let wait = running.deadline().map_or(BY, |by| by.saturating_sub(now()));
        poll.wait(wait).unwrap();
    }
}

#[test]
fn interruption_can_prevent_a_spawn_or_reap_a_running_command() {
    use stdx::process::{Bound, Echo, Run, run_interruptible};

    let how = Run::new(Bound::Within(BY), Echo::Silent);
    let mut absent = command("pumpkin-absent", Environment::Only(&[]));
    assert!(
        run_interruptible(&mut absent, how, &|| true)
            .unwrap()
            .is_none()
    );

    let dir = scratch();
    let mut child = command("sh", Environment::Only(&["PATH"]));
    child
        .current_dir(dir.path())
        .args(["-c", "echo $$ > pid && touch ready && exec sleep 60"]);
    let ready = dir.path().join("ready");
    assert!(
        run_interruptible(&mut child, how, &|| ready.exists())
            .unwrap()
            .is_none()
    );
    let leader = wait_for_pid(&dir.path().join("pid"));
    assert!(matches!(
        waitpid(Some(leader), WaitOptions::NOHANG),
        Err(rustix::io::Errno::CHILD)
    ));
}

#[test]
fn one_poll_drives_input_and_both_outputs() {
    exchange(&mut Poll::epoll().unwrap());
    match Poll::ring() {
        Ok(mut poll) => exchange(&mut poll),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) => {}
        Err(error) => panic!("opening the ring: {error}"),
    }
}

fn exchange(poll: &mut Poll<Rc<dyn AsFd>>) {
    let mut cmd = command("sh", Environment::Only(&["PATH"]));
    cmd.args(["-c", "head --bytes=200000 /dev/zero >&2; cat"]);
    let input = vec![b'x'; 300_000];
    let run = Started::spawn(&mut cmd, Some(input.clone()), || Duration::ZERO, BY)
        .unwrap()
        .watch();
    let output = drive(poll, run, Duration::ZERO).unwrap();
    assert_eq!(output.stdout, input);
    assert_eq!(output.stderr, vec![0; 200_000]);

    cmd = command("sh", Environment::Only(&["PATH"]));
    cmd.args(["-c", "echo unavailable >&2; exit 7"]);
    let run = Started::spawn(&mut cmd, None, || Duration::ZERO, BY)
        .unwrap()
        .watch();
    let failure = drive(poll, run, Duration::ZERO).unwrap_err();
    assert_eq!(failure.reported(), "unavailable");
    assert!(matches!(failure, Failure::Exited { output, .. } if output.status.code() == Some(7)));
}

#[test]
fn timeout_and_cancellation_reap_the_leader_and_kill_its_group() {
    set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    for cancel in [true, false] {
        let dir = scratch();
        let mut cmd = command("sh", Environment::Only(&["PATH"]));
        cmd.current_dir(dir.path()).args([
            "-c",
            "echo $$ > leader; sleep 60 >/dev/null 2>&1 & echo $! > child; exec 1>&- 2>&-; wait",
        ]);
        let mut run = Started::spawn(&mut cmd, None, || Duration::ZERO, BY)
            .unwrap()
            .watch();
        // Closing both pipes publishes both PIDs and leaves only the exit to watch.
        for source in run.sources() {
            stdx::net::wait_readable(&source.fd, BY).unwrap();
        }
        assert!(run.step(|| Duration::ZERO).is_none());
        assert!(run.sources().all(|s| s.channel == Channel::Exit));
        if run.sources().next().is_none() {
            assert!(run.deadline().is_some_and(|at| at < BY));
        }
        let read_pid = |name| {
            let text = std::fs::read_to_string(dir.path().join(name)).unwrap();
            Pid::from_raw(text.trim().parse().unwrap()).unwrap()
        };
        let leader = read_pid("leader");
        let child = read_pid("child");
        if cancel {
            run.cancel();
            assert!(matches!(
                drive(&mut Poll::epoll().unwrap(), run, Duration::ZERO),
                Err(Failure::Unwatched { error, .. }) if error.kind() == ErrorKind::Interrupted
            ));
        } else {
            assert!(matches!(
                drive(&mut Poll::epoll().unwrap(), run, BY),
                Err(Failure::Unended { started: true, .. })
            ));
        }
        assert!(matches!(
            waitpid(Some(leader), WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));
        assert_process_gone(child);
    }
}

#[test]
fn cancellation_refuses_a_group_after_an_external_reap() {
    use rustix::process::{Signal, kill_process};

    set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let mut cmd = command("sh", Environment::Only(&["PATH"]));
    cmd.current_dir(dir.path())
        .args(["-c", "sleep 60 & echo $! > child; echo $$ > leader"]);
    let mut run = Started::spawn(&mut cmd, None, || Duration::ZERO, BY)
        .unwrap()
        .watch();
    let leader = wait_for_pid(&dir.path().join("leader"));
    let child = wait_for_pid(&dir.path().join("child"));
    waitpid(Some(leader), WaitOptions::empty())
        .unwrap()
        .unwrap();
    run.cancel();
    assert_eq!(run.deadline(), Some(Duration::ZERO));
    assert!(run.sources().next().is_none());
    assert!(matches!(
        run.step(|| Duration::ZERO),
        Some(Err(Failure::Unwatched { error, .. })) if error.raw_os_error() == Some(libc::ECHILD)
    ));
    kill_process(child, Signal::TERM).unwrap();
    let (_, status) = waitpid(Some(child), WaitOptions::empty()).unwrap().unwrap();
    assert_eq!(status.terminating_signal(), Some(Signal::TERM.as_raw()));
}

#[test]
fn dropping_a_spawn_reply_kills_and_reaps_its_child() {
    let dir = scratch();
    let mut cmd = command("sh", Environment::Only(&["PATH"]));
    cmd.current_dir(dir.path())
        .args(["-c", "echo $$ > pid; exec sleep 60"]);
    let child = Started::spawn(&mut cmd, None, || Duration::ZERO, BY).unwrap();
    let leader = wait_for_pid(&dir.path().join("pid"));
    drop(child);
    assert!(matches!(
        waitpid(Some(leader), WaitOptions::NOHANG),
        Err(rustix::io::Errno::CHILD)
    ));
}

#[test]
fn an_expired_command_never_starts() {
    let mut cmd = command("does-not-exist", Environment::Only(&[]));
    assert!(matches!(
        Started::spawn(&mut cmd, None, || BY, BY),
        Err(Failure::Unended { started: false, .. })
    ));
}

fn expire_during_step(mut run: Running, pid: Pid) {
    let time = std::cell::Cell::new(Duration::ZERO);
    let output = run
        .step(|| time.replace(BY))
        .unwrap_or_else(|| drive(&mut Poll::epoll().unwrap(), run, BY));
    assert!(matches!(
        output,
        Err(Failure::Unended { started: true, .. })
    ));
    assert!(matches!(
        waitpid(Some(pid), WaitOptions::NOHANG),
        Err(rustix::io::Errno::CHILD)
    ));
}

#[test]
fn expiry_while_draining_output_prevents_a_write() {
    let dir = scratch();
    let mut cmd = command("sh", Environment::Only(&[]));
    cmd.current_dir(dir.path())
        .args(["-c", "echo $$ > pid; kill -STOP $$"]);
    let request = Some(b"request".to_vec());
    let run = Started::spawn(&mut cmd, request, || Duration::ZERO, BY)
        .unwrap()
        .watch();
    let pid = wait_for_pid(&dir.path().join("pid"));
    // Keep the read end to check for a late write even after the child dies.
    let input = std::fs::File::open(format!("/proc/{pid}/fd/0")).unwrap();
    expire_during_step(run, pid);
    assert_eq!(std::io::read_to_string(input).unwrap(), "");
}

#[test]
fn an_exit_observed_at_the_deadline_times_out() {
    use rustix::process::{WaitId, WaitIdOptions, waitid};

    let dir = scratch();
    let mut cmd = command("sh", Environment::Only(&[]));
    cmd.current_dir(dir.path()).args(["-c", "echo $$ > pid"]);
    let child = Started::spawn(&mut cmd, None, || Duration::ZERO, BY).unwrap();
    let pid = wait_for_pid(&dir.path().join("pid"));
    waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    )
    .unwrap();
    expire_during_step(child.watch(), pid);
}

#[test]
fn an_exited_leader_does_not_wake_the_loop_while_a_descendant_holds_a_pipe() {
    use rustix::process::{WaitId, WaitIdOptions, waitid};

    set_child_subreaper(Some(rustix::process::getpid())).unwrap();
    let dir = scratch();
    let mut cmd = command("sh", Environment::Only(&["PATH"]));
    cmd.current_dir(dir.path())
        .args(["-c", "echo $$ > leader; sleep 60 & echo $! > child; exit 0"]);
    let mut run = Started::spawn(&mut cmd, None, || Duration::ZERO, BY)
        .unwrap()
        .watch();
    let leader = wait_for_pid(&dir.path().join("leader"));
    waitid(
        WaitId::Pid(leader),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    )
    .unwrap();
    let child = wait_for_pid(&dir.path().join("child"));
    assert!(run.step(|| Duration::ZERO).is_none());
    assert_eq!(
        run.sources()
            .map(|source| source.channel)
            .collect::<Vec<_>>(),
        [Channel::Stdout, Channel::Stderr]
    );
    assert_eq!(run.deadline(), Some(BY));
    assert!(matches!(
        drive(&mut Poll::epoll().unwrap(), run, BY),
        Err(Failure::Unended { started: true, .. })
    ));
    assert_process_gone(child);
}
