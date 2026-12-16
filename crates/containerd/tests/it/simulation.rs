#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use containerd::RunConfig;

use super::{owned, sample_run_config};

fn assert_daemon_clean(daemon: &containerd::simulation::Daemon) {
    let live = daemon.inventory();
    assert!(live.leases.is_empty() && live.pins.is_empty());
    assert!(live.snapshots.is_empty() && live.containers.is_empty());
    assert!(live.tasks.is_empty() && live.logs.is_empty());
}

fn create<'a>(
    wire: containerd::simulation::Wire<'a>,
    config: &RunConfig,
) -> Result<containerd::operation::Operation<containerd::simulation::Wire<'a>>, String> {
    containerd::operation::Operation::create(
        wire,
        containerd::DEFAULT_NAMESPACE,
        config,
        "pumpkin.run",
        jiff::Timestamp::UNIX_EPOCH,
        config.timeout,
    )
}

#[test]
fn container_ids_are_checked_before_the_first_lease() {
    use containerd::simulation::Daemon;

    let daemon = Daemon::new(std::num::NonZeroUsize::MIN);
    let mut config = tracked_config();
    config.id = "A1.b-C_d".to_owned();
    assert!(create(daemon.wire(), &config).is_ok());
    config.id = "a".repeat(76);
    assert!(create(daemon.wire(), &config).is_ok());
    for id in ["", ".a", "a-", "a._b", "a/b", "aé", &"a".repeat(77)] {
        config.id = id.to_owned();
        let error = create(daemon.wire(), &config).err().unwrap();
        assert!(error.contains("container ID"), "{error}");
    }
    assert!(daemon.inventory().reached.is_empty());
    assert_daemon_clean(&daemon);
}

#[test]
fn label_bytes_are_bounded_before_the_first_lease() {
    use containerd::simulation::Daemon;

    let daemon = Daemon::new(std::num::NonZeroUsize::MIN);
    let mut config = tracked_config();
    let value = format!("/{}", "é".repeat(2042));
    config.labels.insert("pumpkin.log".into(), value.clone());
    assert!(create(daemon.wire(), &config).is_ok());
    config.labels.insert("pumpkin.log".into(), value + "x");
    let error = create(daemon.wire(), &config).err().unwrap();
    assert!(error.contains("4097-byte label"), "{error}");
    assert!(daemon.inventory().reached.is_empty());
    assert_daemon_clean(&daemon);
}

fn tracked_config() -> RunConfig {
    let mut config = sample_run_config("ours.box");
    config.labels.insert("pumpkin.run".into(), "ours".into());
    config
        .labels
        .insert("log".into(), config.log_path.as_str().to_owned());
    config
}

#[test]
fn cancelling_a_task_create_before_and_after_its_rejection() {
    use containerd::Creation;
    use containerd::operation::Step;
    use containerd::simulation::{Daemon, Fault, Rpc};
    use stdx::reactor::Interest;

    let config = tracked_config();
    for received in [false, true] {
        let daemon = Daemon::new(std::num::NonZeroUsize::MIN);
        daemon.arm(Fault::RejectTask, 0);
        let wire = daemon.wire();
        let ready = wire.readiness();
        let mut create = create(wire, &config).unwrap();
        let mut saved = Creation::NotStarted;
        let mut cancelled = false;
        let why = loop {
            match create.step(daemon.clock.now()) {
                Step::Again => continue,
                Step::Checkpoint(at) => saved = at,
                Step::Wait(interest, _) => {
                    if daemon.inventory().pending_fault().is_some()
                        || received && interest == Interest::Read
                    {
                        assert!(ready.ready(interest));
                        continue;
                    }
                }
                Step::Done(result) => break result.unwrap_err(),
                Step::Check(_) | Step::Unlink(_) => panic!("unexpected removal during create"),
            }
            // Stop at the first wait after dispatch, or let the rejection arrive
            // and stop before the next write to the daemon.
            if daemon.inventory().pending_fault().is_none() {
                create.cancel(daemon.clock.now());
                cancelled = true;
            }
        };
        assert!(cancelled);
        {
            let live = daemon.inventory();
            assert_eq!(live.reached[&Rpc::CreateTask], 1);
            assert!(!live.reached.contains_key(&Rpc::UpdateContainer));
            assert!(live.tasks.is_empty());
        }
        daemon
            .confirm(&config.id, saved, "pumpkin.run", "ours")
            .unwrap();
        if received {
            assert!(why.contains("Unknown"), "{why}");
            assert_eq!(saved, Creation::Container);
            remove_on_readiness(&daemon, &config);
        } else {
            assert_eq!(saved, Creation::Task);
            assert!(daemon.remove(&config.id, owned).is_err());
            assert!(daemon.inventory().containers.contains_key(&config.id));
            assert!(daemon.inventory().snapshots.contains_key(&config.id));
            assert_eq!(daemon.inventory().logs.len(), 1);
            assert_eq!(daemon.list("").unwrap(), [config.id.as_str()]);
        }
    }
}

#[test]
fn the_owner_controls_progress_and_deadlines_on_a_fragmented_connection() {
    use std::num::NonZeroUsize;

    use containerd::Creation::{Container, Lease, Task};
    use containerd::operation::Step;
    use containerd::simulation::{Daemon, Fault, Rpc};
    use stdx::reactor::Interest;

    enum Case {
        Complete,
        Expire,
        Cancel,
        LostReply,
    }

    let config = tracked_config();
    for case in [Case::Complete, Case::Expire, Case::Cancel, Case::LostReply] {
        let stop = matches!(case, Case::Expire | Case::Cancel);
        let daemon = Daemon::new(NonZeroUsize::MIN);
        if matches!(case, Case::LostReply) {
            daemon.arm(Fault::After(Rpc::CreateTask), 0);
        }
        let wire = daemon.wire();
        let ready = wire.readiness();
        assert!(!ready.ready(Interest::Read));
        let mut create = create(wire, &config).unwrap();
        let mut checkpoints = Vec::new();
        let mut partial = false;
        let result = loop {
            match create.step(daemon.clock.now()) {
                Step::Again => {}
                Step::Checkpoint(at) => checkpoints.push(at),
                Step::Wait(interest, until) => {
                    assert_eq!(until, config.timeout);
                    if stop && checkpoints.last() == Some(&Task) && interest == Interest::Write {
                        // Stop after sending just one byte of Tasks/Create.
                        if partial {
                            if matches!(case, Case::Cancel) {
                                create.cancel(daemon.clock.now());
                            } else {
                                daemon.clock.elapse(until);
                            }
                            continue;
                        }
                        partial = true;
                    }
                    assert!(ready.ready(interest));
                }
                Step::Done(result) => break result,
                Step::Check(_) | Step::Unlink(_) => panic!("unexpected removal during create"),
            }
        };
        assert_eq!(daemon.inventory().pending_fault(), None);
        assert_eq!(result.is_ok(), matches!(case, Case::Complete), "{result:?}");
        assert_eq!(daemon.inventory().tasks.contains_key(&config.id), !stop);
        if matches!(case, Case::Expire) {
            assert_eq!(daemon.clock.now(), config.timeout);
        } else {
            assert_eq!(daemon.clock.now(), Duration::ZERO);
        }
        if stop {
            assert_eq!(checkpoints, [Lease, Container, Task, Container]);
            assert!(!daemon.inventory().reached.contains_key(&Rpc::CreateTask));
            daemon
                .confirm(&config.id, Container, "pumpkin.run", "ours")
                .unwrap();
        } else {
            assert_eq!(checkpoints, [Lease, Container, Task]);
        }
        remove_on_readiness(&daemon, &config);
    }
}

fn remove_on_readiness(daemon: &containerd::simulation::Daemon, config: &RunConfig) {
    use containerd::operation::{Operation, Step};

    let now = daemon.clock.now();
    let wire = daemon.wire();
    let ready = wire.readiness();
    let mut remove = Operation::remove(wire, containerd::DEFAULT_NAMESPACE, &config.id, now);
    loop {
        match remove.step(now) {
            Step::Again => {}
            Step::Wait(interest, _) => assert!(ready.ready(interest)),
            Step::Checkpoint(_) => panic!("unexpected creation during remove"),
            Step::Check(labels) => {
                let result = owned(labels).map(|_| labels.get("log").map(PathBuf::from));
                remove.checked(result);
            }
            Step::Unlink(path) => {
                assert_eq!(path, Path::new(config.log_path.as_str()));
                assert!(daemon.inventory().tasks.is_empty());
                let result = daemon.unlink(path);
                remove.unlinked(result);
            }
            Step::Done(result) => break result.unwrap(),
        }
    }
    assert_eq!(daemon.clock.now(), now);
    assert_daemon_clean(daemon);
}
