use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::time::{Duration, SystemTime};

use test_support::TestDir;

use super::{REMOVING_PREFIX, STAGE_PREFIX, proc_exe_releases, prune_releases_in};

#[test]
fn pruning_keeps_the_newest_three_and_what_runs_or_is_current() {
    let dir = TestDir::new();
    let releases = dir.path().join("releases");
    fs::create_dir_all(&releases).unwrap();

    let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for idx in 1..=6_u64 {
        let tag = format!("v0.{idx}.0");
        let path = releases.join(&tag);
        fs::create_dir_all(path.join("bin")).unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(base + Duration::from_secs(idx * 60))
            .unwrap();
    }
    let stage_leftover = releases.join(format!("{STAGE_PREFIX}ab12cd"));
    let removing_leftover = releases.join(format!("{REMOVING_PREFIX}ef34gh"));
    fs::create_dir_all(&stage_leftover).unwrap();
    fs::create_dir_all(removing_leftover.join("release")).unwrap();

    let proc_dir = dir.path().join("proc");
    fs::create_dir_all(proc_dir.join("1234")).unwrap();
    symlink(
        releases.join("v0.2.0/bin/pumpkin"),
        proc_dir.join("1234/exe"),
    )
    .unwrap();

    let mut protected = proc_exe_releases(&proc_dir, &releases);
    protected.insert("v0.1.0".to_owned());

    let (removed, warnings) = prune_releases_in(&releases, &protected);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(removed, vec!["v0.3.0".to_owned()]);
    assert!(!releases.join("v0.3.0").exists());
    assert!(!stage_leftover.exists());
    assert!(!removing_leftover.exists());
    for kept in ["v0.1.0", "v0.2.0", "v0.4.0", "v0.5.0", "v0.6.0"] {
        assert!(releases.join(kept).is_dir(), "{kept} should be kept");
    }
}
