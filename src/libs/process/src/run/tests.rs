//! Script when a child exits independently of when its pipes close.

use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt as _;
use std::process::ExitStatus;
use std::time::Duration;

use self::Behavior::{ExitsAfter, Missing, Unkillable};
use super::{Bound, Echo, Failure, Group, Launch, Process, Run, Set, Stream, Watched, one};

const MS: Duration = Duration::from_millis(1);

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Kill,
    KillGroup,
    Reap,
}

#[derive(Default)]
struct Script {
    now: Cell<Duration>,
    log: RefCell<Vec<Action>>,
}

enum Behavior {
    ExitsAfter(Duration),
    Missing,
    Unkillable,
}

struct Program<'a>(&'a Script, Behavior);

struct Child<'a> {
    script: &'a Script,
    by: Duration,
    exit: Option<Duration>,
}

impl<'a> Launch for Program<'a> {
    type Child = Child<'a>;

    fn name(&self) -> String {
        "child".to_owned()
    }

    fn launch<I>(
        self,
        name: &str,
        how: Run<'_>,
        group: Group,
        input: I,
    ) -> Result<Watched<I, Self::Child>, Failure> {
        let (Bound::Within(timeout), Echo::Silent) = (how.bound, how.echo) else {
            panic!("the script takes silent commands with relative bounds")
        };
        let Self(script, program) = self;
        let now = script.now.get();
        let exit = match program {
            Behavior::Missing => {
                return Err(Failure::Unstarted {
                    name: name.to_owned(),
                    error: io::ErrorKind::NotFound.into(),
                    expected: "a child".to_owned(),
                });
            }
            Behavior::ExitsAfter(after) => Some(now + after),
            Behavior::Unkillable => None,
        };
        let child = Child {
            script,
            by: now + timeout,
            exit,
        };
        let stdin = how.input.map(|_| Full);
        let stdout = matches!(how.stdout, Stream::Captured).then_some(b"out".as_slice());
        let stderr = matches!(how.stderr, Stream::Captured).then_some(b"err".as_slice());
        Ok(Watched::new(child, group, input, stdin, stdout, stderr))
    }
}

// The child or a descendant holds stdin open but takes no input.
struct Full;

impl Write for Full {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Process for Child<'_> {
    type Input = Full;
    type Output = &'static [u8];

    fn remaining(&self) -> Option<Duration> {
        self.by
            .checked_sub(self.script.now.get())
            .filter(|d| !d.is_zero())
    }

    fn exited(&self) -> io::Result<bool> {
        Ok(self.exit.is_some_and(|at| self.script.now.get() >= at))
    }

    fn kill_group(&mut self) -> io::Result<()> {
        self.script.log.borrow_mut().push(Action::KillGroup);
        if self.exit.is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    fn kill(&mut self) -> io::Result<()> {
        self.script.log.borrow_mut().push(Action::Kill);
        Ok(())
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        self.script.log.borrow_mut().push(Action::Reap);
        Ok(ExitStatus::from_raw(0))
    }

    fn wait<T, I>(runs: &[(T, Watched<I, Self>)], timeout: Duration) -> io::Result<()> {
        let clock = runs[0].1.process.script;
        assert!(
            runs.iter()
                .all(|(_, run)| std::ptr::eq(clock, run.process.script))
        );
        let now = &clock.now;
        assert!(!timeout.is_zero());
        let exits = runs.iter().filter_map(|(_, run)| run.process.exit);
        let until = now.get() + timeout;
        now.set(
            exits
                .filter(|&at| at > now.get())
                .fold(until, Duration::min),
        );
        Ok(())
    }
}

#[test]
fn a_full_pipe_survives_its_child_but_not_its_bound() {
    let script = Script::default();
    let mut runs = Set::default();
    let how = Run::new(Bound::Within(6 * MS), Echo::Silent);
    runs.start("held", Program(&script, ExitsAfter(MS)), how.input(b"data"));
    runs.start("other", Program(&script, ExitsAfter(MS)), how.foreground());
    let (tag, output) = runs.next().unwrap();
    assert_eq!(tag, "other");
    let output = output.unwrap();
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"err");
    assert_eq!(script.log.take(), [Action::Reap]);

    assert!(matches!(
        runs.next(),
        Some(("held", Err(Failure::Unended { started: true, .. })))
    ));
    assert_eq!(script.now.get(), 6 * MS);
    assert_eq!(script.log.take(), [Action::KillGroup, Action::Reap]);
    assert!(runs.next().is_none());
}

#[test]
fn only_a_continuous_wait_accepts_an_end_at_the_bound() {
    let script = Script::default();
    let how = Run::new(Bound::Within(MS), Echo::Silent);
    assert!(one(Program(&script, ExitsAfter(MS)), how).is_ok());
    assert_eq!(script.now.get(), MS);
    assert_eq!(script.log.take(), [Action::KillGroup, Action::Reap]);
    let mut runs = Set::default();
    runs.start((), Program(&script, ExitsAfter(MS)), how);
    assert!(matches!(
        runs.next(),
        Some(((), Err(Failure::Unended { started: true, .. })))
    ));
    assert_eq!(script.now.get(), 2 * MS);
    assert_eq!(script.log.take(), [Action::KillGroup, Action::Reap]);
}

#[test]
fn a_late_exit_does_not_time_out_another_child() {
    let script = Script::default();
    let mut runs = Set::default();
    for (tag, limit) in [("late", MS), ("healthy", 4 * MS)] {
        runs.start(
            tag,
            Program(&script, ExitsAfter(2 * MS)),
            Run::new(Bound::Within(limit), Echo::Silent),
        );
    }
    // Both children have exited by the time the caller asks for a result.
    script.now.set(3 * MS);
    let mut results: std::collections::BTreeMap<_, _> = runs.collect();
    assert!(matches!(
        results.remove("late"),
        Some(Err(Failure::Unended { started: true, .. }))
    ));
    assert!(results.remove("healthy").unwrap().is_ok());
    assert_eq!(
        script.log.take(),
        [
            Action::KillGroup,
            Action::Reap,
            Action::KillGroup,
            Action::Reap
        ]
    );
}

#[test]
fn a_failed_start_does_not_wait_for_the_running_child() {
    let script = Script::default();
    let mut runs = Set::default();
    let how = Run::new(Bound::Within(MS), Echo::Silent);
    runs.start(
        "running",
        Program(&script, ExitsAfter(2 * MS)),
        how.foreground(),
    );
    runs.start("missing", Program(&script, Missing), how);
    assert!(matches!(
        runs.next(),
        Some(("missing", Err(Failure::Unstarted { .. })))
    ));
    assert_eq!(script.now.get(), Duration::ZERO);
    drop(runs);
    assert_eq!(script.log.take(), [Action::Kill, Action::Reap]);
}

#[test]
fn a_refused_kill_is_reported_without_waiting_to_reap() {
    let script = Script::default();
    let how = Run::new(Bound::Within(MS), Echo::Silent);
    let result = one(Program(&script, Unkillable), how);
    let Err(Failure::Unwatched { error, .. }) = result else {
        panic!("expected failure to stop the child")
    };
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(script.log.take(), [Action::KillGroup]);
}
