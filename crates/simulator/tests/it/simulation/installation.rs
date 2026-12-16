use serde_json::json;

use super::{focused, simulator};

#[test]
fn clients_copy_across_recovery_while_another_workflow_runs() {
    let batch = focused("installation", "67");
    let scene = &batch["installation"];
    assert_eq!(scene["planned"], 7);
    assert_eq!(scene["completed"], 5);
    assert_eq!(scene["rejected"], 2);
    assert_eq!(scene["watchers"], 21);
    assert_eq!(scene["later_waits"], 3);
    assert_eq!(scene["local_reuse"], 2);
    assert_eq!(scene["followed"], 22);
    assert!(scene["live_messages"].as_u64().unwrap() > 0);
    assert_eq!(
        scene["overlaps"],
        json!({
            "build_and_run": 1, "independent_hosts": 1, "reap_and_run": 1,
            "copy_and_run": 1, "copy_and_reap": 1,
        })
    );
    let clients = &batch["clients"];
    assert_eq!(clients["delayed"], 1);
    assert_eq!(clients["stale_ack"], 1);
    assert_eq!(clients["refreshed"], 1);
    assert_eq!(clients["refresh_cuts"], 3);
    assert_eq!(clients["pruned"], 5);
}

#[test]
fn a_later_wave_reuses_images_and_leaves_old_allocations_alone() {
    let batch = focused("installation", "174");
    let scene = &batch["installation"];
    assert_eq!(scene["virtual_days"], 197);
    assert_eq!(scene["old_cache"], 6);
    assert_eq!(scene["old_records"], 1);
    assert_eq!(scene["old_sandboxes"], 2);
    assert_eq!(scene["lost"], 2);
    assert_eq!(scene["abandoned"], 1);
    assert_eq!(scene["reaped"], 1);
    assert_eq!(batch["clients"]["retained"], 1);
    assert_eq!(batch["clients"]["stale_ack"], 2);
}

#[test]
fn cancellation_reaches_the_paused_driver_and_a_separate_build() {
    let batch = focused("installation", "162");
    let scene = &batch["installation"];
    assert_eq!(scene["paused"], 1);
    assert_eq!(scene["cancelled"], 1);
    assert_eq!(scene["faults"]["Build(Cancel)"], 1);
    assert_eq!(scene["rejected"], 1);
    assert_eq!(scene["cancelled_builds"], 1);
    assert_eq!(scene["stopping"], 1);
    assert_eq!(scene["cancel_cuts"], 1);
    assert_eq!(scene["cancel_copies"], 0);
    assert_eq!(scene["followed"], 6);
    assert_eq!(batch["clients"]["pruned"], 2);
}

#[test]
fn cancellation_and_following_copy_to_separate_destinations() {
    let batch = focused("installation", "150");
    let scene = &batch["installation"];
    assert_eq!(scene["cancel_copies"], 1);
    assert_eq!(scene["stopping"], 1);
    assert_eq!(scene["watchers"], 5);
    assert_eq!(batch["clients"]["copies"], 6);
}

#[test]
fn local_runs_need_no_controller_or_copies() {
    let batch = focused("installation", "258");
    let scene = &batch["installation"];
    assert_eq!(scene["local"], 1);
    assert_eq!(scene["completed"], 1);
    assert_eq!(scene["watchers"], 0);
    for count in batch["clients"].as_object().unwrap().values() {
        assert_eq!(count, 0);
    }
}

#[test]
fn a_campaign_runs_the_same_installation_as_an_isolated_replay() {
    let batch = simulator(&["--seed", "5", "--count", "1"]).unwrap();
    let replay = focused("installation", "5");
    assert_eq!(batch["installation"], replay["installation"]);
    assert_eq!(batch["clients"], replay["clients"]);
    assert_eq!(batch["installation"]["hosts"], json!({"3":1}));
    assert_eq!(batch["overlapping_pairs"], 1);
    assert_eq!(batch["language"]["checked"], 1);
}
