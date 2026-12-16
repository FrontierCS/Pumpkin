use std::ffi::OsString;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use provider::command::{Cause, Command, Output, Step};
use schema::ir::Name;

use super::{Cloud, RUN, Scenario};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pending {
    Create,
    Setup,
}

#[test]
fn a_conflict_during_shutdown_still_drains_an_accepted_create() {
    super::exercise(Scenario::Conflict(Pending::Create));
}

#[test]
fn a_conflict_stops_setup_queued_in_the_same_turn() {
    super::exercise(Scenario::Conflict(Pending::Setup));
}

#[derive(Default)]
pub(super) struct Progress(Mutex<Stage>);

#[derive(Default)]
enum Stage {
    #[default]
    Waiting,
    Queued,
    Spawning(mpsc::Sender<()>),
    Created,
    Prepared,
    Cancelled,
}

impl Progress {
    // Only the third launch is runnable when it arms this clock read.
    pub(super) fn hold(&self) {
        let mut stage = self.0.lock().unwrap();
        if matches!(*stage, Stage::Queued) {
            let (resume, wait) = mpsc::channel();
            *stage = Stage::Spawning(resume);
            drop(stage);
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
        }
    }
}

pub(super) enum Participant<'a> {
    First(&'a Cloud),
    Second(&'a Cloud),
    Third(&'a Cloud, Pending),
}

impl Drop for Participant<'_> {
    fn drop(&mut self) {
        // Done can wait for a claim receipt. The first launch must finish on
        // the next turn, after the conflicting second launch has retired.
        if let Self::Second(cloud) = self {
            assert!(!cloud.failed.replace(true));
        }
    }
}

impl<'a> Participant<'a> {
    pub(super) fn new(cloud: &'a Cloud, pending: Pending, role: &Name) -> Self {
        if role == &Name::from_static("first") {
            Self::First(cloud)
        } else if role == &Name::from_static("second") {
            Self::Second(cloud)
        } else {
            assert_eq!(role, &Name::from_static("third"));
            Self::Third(cloud, pending)
        }
    }

    pub(super) fn prepare(&self) -> bool {
        match self {
            Self::First(_) => true,
            Self::Second(cloud) => cloud.completed.borrow().len() == 1,
            Self::Third(cloud, pending) => {
                if cloud.completed.borrow().len() < 2 {
                    return false;
                }
                if *pending == Pending::Create {
                    *cloud.disk.spawn.0.lock().unwrap() = Stage::Queued;
                }
                true
            }
        }
    }

    pub(super) fn protect<C>(
        &self,
        now: Duration,
        output: Option<Output>,
        command: impl Fn(&'static str, Vec<OsString>) -> Command,
    ) -> Step<Result<C, String>> {
        let waiting = Step::Sleep(now + Duration::from_millis(1));
        match self {
            Self::First(cloud) => {
                if !cloud.failed.get() {
                    return waiting;
                }
                if let Stage::Spawning(resume) = &*cloud.disk.spawn.0.lock().unwrap() {
                    resume.send(()).unwrap();
                }
            }
            Self::Second(cloud) => {
                if !matches!(
                    *cloud.disk.spawn.0.lock().unwrap(),
                    Stage::Spawning(_) | Stage::Prepared
                ) {
                    return waiting;
                }
            }
            Self::Third(cloud, Pending::Create) => {
                assert!(cloud.failed.get());
                let mut stage = cloud.disk.spawn.0.lock().unwrap();
                assert!(matches!(*stage, Stage::Spawning(_)));
                *stage = Stage::Created;
            }
            Self::Third(cloud, Pending::Setup) => {
                let mut stage = cloud.disk.spawn.0.lock().unwrap();
                match (&*stage, output) {
                    (Stage::Waiting, None) => {
                        return Step::Setup(command("/usr/bin/true", Vec::new()));
                    }
                    (Stage::Waiting, Some(Ok(_))) => *stage = Stage::Prepared,
                    (Stage::Prepared, None) => {}
                    (Stage::Prepared, Some(Err(why))) => {
                        assert!(matches!(why.cause, Cause::Unstarted));
                        *stage = Stage::Cancelled;
                        return Step::Done(Err("setup cancelled".into()));
                    }
                    _ => panic!("unexpected setup result"),
                }
                if !cloud.failed.get() {
                    return Step::Sleep(Duration::ZERO);
                }
                let path = cloud.record.join("dispatched").into_os_string();
                return Step::Setup(command("/usr/bin/touch", vec![path]));
            }
        }
        Step::Done(Err("startup failed".into()))
    }
}

pub(super) fn check(cloud: &Cloud, pending: Pending) {
    assert_eq!(
        *cloud.completed.borrow(),
        ["agent-0", "agent-1", "agent-2"]
            .map(Name::from_static)
            .into()
    );
    assert!(!cloud.record.join("dispatched").exists());
    assert!(matches!(
        (pending, &*cloud.disk.spawn.0.lock().unwrap()),
        (Pending::Create, Stage::Created) | (Pending::Setup, Stage::Cancelled)
    ));
    let file = std::fs::File::open(cloud.record.join(ownership::FILE)).unwrap();
    let slots = ownership::Snapshot::read(RUN, file).unwrap().slots;
    assert_eq!(slots.len(), 3);
    for slot in ["agents/first", "agents/second", "agents/third"] {
        assert_eq!(slots[slot].deleted(), Some(true), "{slot}");
    }
}
