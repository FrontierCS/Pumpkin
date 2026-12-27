use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::time::{Duration, SystemTime};

use test_support::TestDir;

use super::{
    REMOVING_PREFIX, STAGE_PREFIX, converge_symlink, current_release_tag, is_executable_file,
    proc_exe_releases, prune_releases_in, release_tag_of,
};

#[test]
fn atomic_symlink_converge_and_regular_file_transition() {
    let dir = TestDir::new();
    let link = dir.path().join("sbin/pumpkin-admin");
    let target_a = dir.path().join("releases/v1/bin/pumpkin-admin");
    let target_b = dir.path().join("releases/v2/bin/pumpkin-admin");

    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::write(&link, b"a regular file").unwrap();
    assert!(converge_symlink(&link, &target_a).unwrap());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), target_a);

    assert!(!converge_symlink(&link, &target_a).unwrap());

    assert!(converge_symlink(&link, &target_b).unwrap());
    assert_eq!(fs::read_link(&link).unwrap(), target_b);

    let dangling = dir.path().join("sbin/dangling");
    symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
    assert!(converge_symlink(&dangling, &target_a).unwrap());
    assert_eq!(fs::read_link(&dangling).unwrap(), target_a);

    let existing_dir = dir.path().join("sbin/a-dir");
    fs::create_dir(&existing_dir).unwrap();
    assert!(converge_symlink(&existing_dir, &target_a).is_err());
}

#[test]
fn release_tag_of_and_is_executable_file() {
    let dir = TestDir::new();
    let releases = Path::new("/opt/pumpkin/releases");
    assert_eq!(
        release_tag_of(
            Path::new("/opt/pumpkin/releases/v0.5.0/bin/pumpkin-admin"),
            releases
        ),
        Some("v0.5.0".to_owned())
    );
    assert_eq!(
        release_tag_of(Path::new("/usr/local/sbin/pumpkin-admin"), releases),
        None
    );
    assert_eq!(
        release_tag_of(
            Path::new("/opt/pumpkin/releases/v0.5.0/sbin/pumpkin-admin"),
            releases
        ),
        None
    );
    assert_eq!(
        release_tag_of(
            Path::new("/opt/pumpkin/releases/.stage.123/bin/pumpkin-admin"),
            releases
        ),
        None
    );

    let exec_file = dir.path().join("bin-exec");
    fs::write(&exec_file, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&exec_file, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(is_executable_file(&exec_file));

    let exec_link = dir.path().join("bin-link");
    symlink(&exec_file, &exec_link).unwrap();
    assert!(is_executable_file(&exec_link));

    let plain_file = dir.path().join("plain");
    fs::write(&plain_file, b"data").unwrap();
    fs::set_permissions(&plain_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!is_executable_file(&plain_file));

    let subdir = dir.path().join("subdir");
    fs::create_dir(&subdir).unwrap();
    assert!(!is_executable_file(&subdir));
    assert!(!is_executable_file(&dir.path().join("missing")));
}

#[test]
fn proc_exe_releases_handles_deleted_suffix() {
    let dir = TestDir::new();
    let releases = dir.path().join("releases");
    let proc_dir = dir.path().join("proc");
    for (pid, target) in [
        ("1234", releases.join("v0.2.0/bin/pumpkin")),
        ("5678", releases.join("v0.4.0/bin/pumpkin (deleted)")),
        ("not-a-pid", releases.join("v0.9.0/bin/pumpkin")),
    ] {
        fs::create_dir_all(proc_dir.join(pid)).unwrap();
        symlink(target, proc_dir.join(pid).join("exe")).unwrap();
    }
    assert_eq!(
        proc_exe_releases(&proc_dir, &releases),
        BTreeSet::from(["v0.2.0".to_owned(), "v0.4.0".to_owned()])
    );
}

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

    let current = dir.path().join("current");
    symlink("releases/v0.1.0", &current).unwrap();
    let proc_dir = dir.path().join("proc");
    fs::create_dir_all(proc_dir.join("1234")).unwrap();
    symlink(
        releases.join("v0.2.0/bin/pumpkin"),
        proc_dir.join("1234/exe"),
    )
    .unwrap();

    let mut protected = proc_exe_releases(&proc_dir, &releases);
    protected.extend(current_release_tag(&current));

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
