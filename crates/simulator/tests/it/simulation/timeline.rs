use std::path::Path;
use std::time::Duration;

use provider::Sweep as _;
use runtime::{
    Observation, SimulationEvent, SimulationFault, SimulationHost, SimulationRecovery,
    SimulationSubmission, Stopped, simulate_hosts,
};
use serde_json::Value;

use super::{Setup, assert_clean, fixture, provider, request, task};

#[test]
fn a_failed_socket_removal_cannot_interrupt_launch_rollback() {
    use runtime::ListenerOperation::Unlink;

    fixture(Setup::Complete, 1, |placed, bodies| {
        let start = || request(placed, bodies, "simulation", Duration::ZERO);
        let at = super::failures::before_task_dispatch();
        for fault in [
            SimulationFault::FailListener(Unlink),
            SimulationFault::DelayListenerReply(Unlink, Duration::from_secs(15)),
        ] {
            let model = provider();
            let host = SimulationHost {
                providers: &task::single(&model),
                epoch: Duration::ZERO,
                drift_ppm: 0,
            };
            let mut finished = false;
            simulate_hosts(&[host], 1, |mut turn, batch| {
                if turn.now.is_zero() {
                    let mut run = start();
                    run.schedule.fault = Some(fault);
                    batch.push(SimulationSubmission { host: 0, run });
                    return Some(at);
                }
                if turn.now == at {
                    assert!(turn.cancel(0));
                }
                for event in turn.events {
                    let SimulationEvent::Ended { result, .. } = event else {
                        panic!("cancelling a run must not restart it");
                    };
                    let report = result.unwrap();
                    assert_clean(&model.daemon.inventory());
                    assert_eq!(
                        report.outcome.unwrap_err(),
                        Stopped::Interrupted(runtime::Signal::Term)
                    );
                    let mut events = report.trace.iter().map(|(_, event)| event);
                    assert!(events.any(|event| *event == Observation::Injected(fault)));
                    assert!(events.any(|event| *event == Observation::Checkpoint(0)));
                    if let SimulationFault::DelayListenerReply(_, delay) = fault {
                        let state = model.daemon.inventory();
                        let removed = state.lifecycle["simulation.agent-0"]
                            .iter()
                            .find_map(|(time, rpc)| {
                                (*rpc == containerd::simulation::Rpc::DeleteContainer)
                                    .then_some(*time)
                            })
                            .unwrap();
                        assert!(removed < at + delay);
                        assert!(turn.now >= at + delay);
                    } else {
                        let log =
                            std::str::from_utf8(&report.files[Path::new("log.jsonl")]).unwrap();
                        assert!(log.contains("the local listener failed to Unlink"));
                    }
                    finished = true;
                }
                None
            })
            .unwrap();
            assert!(finished);
        }
    });
}

#[test]
fn a_paused_driver_receives_cancellation_while_another_host_finishes() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let first = provider();
        let second = provider();
        let epoch = Duration::from_hours(24 * 13);
        let horizon = Duration::from_hours(24 * 250);
        let hosts = [
            SimulationHost {
                providers: &task::single(&first),
                epoch,
                drift_ppm: 1000,
            },
            SimulationHost {
                providers: &task::single(&second),
                epoch: Duration::ZERO,
                drift_ppm: -1500,
            },
        ];
        let mut ended = Vec::new();
        let mut prefix = Vec::new();
        let resume = Duration::from_secs(3);
        simulate_hosts(&hosts, 2, |mut turn, batch| {
            if turn.now.is_zero() {
                let mut run = request(placed, bodies, "slow", Duration::ZERO);
                run.schedule.fault = Some(SimulationFault::DelayPayload(Duration::from_secs(2)));
                batch.push(SimulationSubmission { host: 0, run });
                let run = request(placed, bodies, "fast", Duration::from_secs(1));
                batch.push(SimulationSubmission { host: 1, run });
                return Some(Duration::from_millis(200));
            }
            if turn.now == Duration::from_millis(200) {
                prefix = turn.follow(0, <[u8]>::to_vec).unwrap();
                assert_eq!(prefix.last(), Some(&b'\n'));
                assert!(turn.pause(0, resume));
                assert!(turn.cancel(0));
            }
            for event in std::mem::take(&mut turn.events) {
                let SimulationEvent::Ended { run, result } = event else {
                    panic!("both hosts should complete without recovery")
                };
                let report = result.unwrap();
                assert!(!turn.cancel(run));
                if run == 0 {
                    assert!(turn.now >= resume);
                    assert!(matches!(report.outcome, Err(Stopped::Interrupted(_))));
                    assert!(report.files[Path::new("log.jsonl")].starts_with(&prefix));
                    assert!(report.trace.iter().any(|(_, event)| matches!(
                        event,
                        Observation::Injected(SimulationFault::DelayPayload(_))
                    )));
                } else {
                    assert!(turn.now < resume);
                    assert!(report.outcome.is_ok());
                    assert_eq!(turn.follow(0, <[u8]>::to_vec).unwrap(), prefix);
                }
                ended.push(run);
            }
            (turn.now < horizon).then_some(horizon)
        })
        .unwrap();
        assert_eq!(ended, [1, 0]);
        assert_eq!(
            first.daemon.clock.now(),
            epoch + horizon + Duration::from_hours(6)
        );
        assert_eq!(second.daemon.clock.now() + Duration::from_hours(9), horizon);
        assert_clean(&first.daemon.inventory());
        assert_clean(&second.daemon.inventory());
    });
}

#[test]
fn a_lost_record_is_readable_until_the_operator_takes_the_lock() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        let model = provider();
        let host = SimulationHost {
            providers: &task::single(&model),
            epoch: Duration::from_hours(48),
            drift_ppm: 0,
        };
        let mut lost = None;
        let mut reaping = false;
        let mut finished = false;
        simulate_hosts(&[host], 1, |mut turn, batch| {
            if turn.now.is_zero() {
                let mut run = request(placed, bodies, "held", turn.now);
                run.schedule.fault = Some(SimulationFault::CrashAfterReply);
                batch.push(SimulationSubmission { host: 0, run });
            }
            for event in std::mem::take(&mut turn.events) {
                match event {
                    SimulationEvent::Lost(run) => {
                        assert!(!turn.pause(run, turn.now + Duration::from_hours(24)));
                        assert!(!turn.cancel(run));
                        let files = turn.lost_record(run).unwrap();
                        assert!(files.contains_key(Path::new("record.json")));
                        assert!(!files.contains_key(Path::new("outcome.json")));
                        assert!(
                            files
                                .iter()
                                .any(|(path, bytes)| path.starts_with("payloads")
                                    && bytes == b"held")
                        );
                        lost = Some((turn.now, files));
                    }
                    SimulationEvent::Reaping(run) => {
                        assert!(turn.lost_record(run).is_none());
                        assert_eq!(turn.now, lost.as_ref().unwrap().0 + Duration::from_secs(2));
                        reaping = true;
                    }
                    SimulationEvent::Ended { run, ref result } => {
                        assert!(reaping && turn.lost_record(run).is_none());
                        let report = result.as_ref().unwrap();
                        assert_eq!(report.deleted, [0]);
                        let (_, files) = lost.take().unwrap();
                        assert_eq!(
                            report.files[Path::new("log.jsonl")],
                            files[Path::new("log.jsonl")]
                        );
                        assert!(report.files.contains_key(Path::new("outcome.json")));
                        finished = true;
                    }
                }
            }
            None
        })
        .unwrap();
        assert!(finished);
        assert_clean(&model.daemon.inventory());
    });
}

#[test]
fn leaving_a_lost_run_preserves_the_record_and_outstanding_sandbox() {
    fixture(Setup::Complete, 1, |placed, bodies| {
        for fault in [
            SimulationFault::CrashAfterReply,
            SimulationFault::CrashAfterVerdict,
        ] {
            let model = provider();
            let mut run = request(placed, bodies, "lost", Duration::ZERO);
            let id = run.run.clone();
            run.schedule.fault = Some(fault);
            run.recovery = SimulationRecovery::Leave;
            let host = SimulationHost {
                providers: &task::single(&model),
                epoch: Duration::ZERO,
                drift_ppm: 0,
            };
            let mut start = Some(run);
            let mut snapshot = None;
            let mut ended = None;
            simulate_hosts(&[host], 1, |mut turn, batch| {
                if let Some(run) = start.take() {
                    batch.push(SimulationSubmission { host: 0, run });
                }
                for event in std::mem::take(&mut turn.events) {
                    match event {
                        SimulationEvent::Lost(run) => {
                            snapshot = Some(turn.lost_record(run).unwrap());
                        }
                        SimulationEvent::Reaping(_) => panic!("no operator requested cleanup"),
                        SimulationEvent::Ended { result, .. } => {
                            let report = result.unwrap();
                            let files = snapshot.take().unwrap();
                            for (path, bytes) in &report.files {
                                assert_eq!(&files[path], bytes);
                            }
                            ended = Some(report);
                        }
                    }
                }
                None
            })
            .unwrap();
            let report = ended.unwrap();
            assert!(report.cleanup_error.is_some());
            assert!(report.before_reap.is_none());
            assert!(!report.trace.iter().any(|(_, event)| matches!(
                event,
                Observation::Recovered { .. } | Observation::Reaped
            )));
            let outcome = report.files.get(Path::new("outcome.json"));
            if fault == SimulationFault::CrashAfterVerdict {
                let saved: Value = serde_json::from_slice(outcome.unwrap()).unwrap();
                assert_eq!(saved["cleanup"], "pending");
                assert_eq!(saved["verdict"]["kind"], "returned");
                assert!(report.outcome.is_ok());
            } else {
                assert!(outcome.is_none() && report.outcome.is_err());
            }
            let live = model.list(&id).unwrap();
            assert_eq!(live.len(), 1);
            assert_eq!(report.live.len(), 1);
            assert_eq!(model.daemon.inventory().containers.len(), 1);
            model.delete(&id, &live).unwrap();
            assert_clean(&model.daemon.inventory());
        }
    });
}

#[test]
fn the_same_clock_cannot_belong_to_independent_hosts() {
    let model = provider();
    for offset in [Duration::ZERO, Duration::from_secs(1)] {
        let mut view = provider();
        view.daemon.clock = model.daemon.clock.since(offset);
        let providers = [task::single(&model), task::single(&view)];
        let hosts = providers.each_ref().map(|providers| SimulationHost {
            providers,
            epoch: Duration::ZERO,
            drift_ppm: 0,
        });
        let result = simulate_hosts(&hosts, 0, |_, _| {
            panic!("hosts must have independent clocks")
        });
        assert!(result.unwrap_err().to_string().contains("distinct clocks"));
    }
}

#[test]
fn a_compute_bound_judge_can_finish_without_io() {
    // Compare half a million leaves without materializing half a million list elements.
    use std::fmt::Write as _;
    let mut source = String::from("x0 = 0");
    for depth in 0..19 {
        write!(source, "\n    x{} = [x{depth}, x{depth}]", depth + 1).unwrap();
    }
    source.push_str("\n    equal = x19 == x19");
    let report = super::run(7, Setup::Target(&source));
    assert!(report.outcome.unwrap().result.is_ok());
}

#[test]
fn a_lost_unlink_reply_during_the_sweep_preserves_the_interruption() {
    use containerd::simulation::Fault::ExitAfterStart;
    use runtime::SimulationRecovery::{Leave, ReapAfter};
    fixture(Setup::Complete, 1, |placed, bodies| {
        let fault = SimulationFault::LoseProviderUnlinkReply;
        for recovery in [Leave, ReapAfter(Duration::from_secs(2))] {
            let model = provider();
            model.daemon.fault.set(Some(ExitAfterStart));
            let host = SimulationHost {
                providers: &task::single(&model),
                epoch: Duration::ZERO,
                drift_ppm: 0,
            };
            let mut run = request(placed, bodies, "held", Duration::ZERO);
            let id = run.run.clone();
            run.schedule.fault = Some(fault);
            run.recovery = recovery;
            let mut start = Some(run);
            let mut lost = None;
            let mut reaping = None;
            let mut ended = None;
            simulate_hosts(&[host], 1, |mut turn, batch| {
                if let Some(run) = start.take() {
                    batch.push(SimulationSubmission { host: 0, run });
                    return Some(Duration::from_millis(100));
                }
                if turn.now == Duration::from_millis(100) {
                    assert!(turn.cancel(0));
                }
                for event in std::mem::take(&mut turn.events) {
                    match event {
                        SimulationEvent::Lost(run) => {
                            let files = turn.lost_record(run).unwrap();
                            assert!(model.daemon.inventory().logs.is_empty());
                            assert_eq!(model.daemon.inventory().containers.len(), 1);
                            lost = Some((turn.now, files[Path::new(ownership::FILE)].clone()));
                        }
                        SimulationEvent::Reaping(_) => reaping = Some(turn.now),
                        SimulationEvent::Ended { result, .. } => ended = Some(result.unwrap()),
                    }
                }
                None
            })
            .unwrap();
            let report = ended.unwrap();
            let (at, claims) = lost.unwrap();
            let interrupted = Stopped::Interrupted(runtime::Signal::Term);
            assert_eq!(report.outcome, Err(interrupted));
            let injected = Observation::Injected(fault);
            assert!(report.trace.iter().any(|(_, event)| *event == injected));
            match recovery {
                Leave => {
                    assert!(reaping.is_none() && report.before_reap.is_none());
                    assert!(report.cleanup_error.is_some() && report.deleted.is_empty());
                    assert_eq!(report.files[Path::new(ownership::FILE)], claims);
                    assert_eq!(report.live, [0].into());
                    model.delete(&id, &model.list(&id).unwrap()).unwrap();
                }
                ReapAfter(delay) => {
                    assert_eq!(reaping, Some(at + delay));
                    let before = report.before_reap.unwrap();
                    assert_eq!(before[Path::new(ownership::FILE)], claims);
                    assert_eq!(report.cleanup_error, None);
                    assert_eq!(report.deleted, [0]);
                    assert!(report.live.is_empty());
                }
            }
            assert_clean(&model.daemon.inventory());
        }
    });
}
