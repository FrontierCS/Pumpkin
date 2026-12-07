//! Tests for envelope 2.1 settings, `drain_reason`, `ReleasePin` parsing, atomic symlink swap,
//! and safe keep-3 release pruning.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::time::{Duration, SystemTime};

use test_support::TestDir;

#[path = "../../src/job/settings/envelope.rs"]
mod envelope;

#[path = "../../src/host/release/layout.rs"]
mod layout;

#[path = "../../src/job/start/preflight.rs"]
mod preflight;

const VALID_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const VALID_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn settings_envelope_and_drain_reason() {
    let parse = |text: &str| {
        let mut table: toml::Table = toml::from_str(text).unwrap();
        envelope::take(&mut table, "settings")
    };

    let v20 = parse("envelope = \"2.0\"\n[deployment]\nname = \"a\"\n").unwrap();
    assert_eq!(v20.version.to_string(), "2.0");
    assert!(!v20.draining);
    assert_eq!(v20.drain_reason, None);

    let v21 = parse(
        "envelope = \"2.1\"\ndraining = true\ndrain_reason = \"  host upgrade  \"\n\
         [deployment]\nname = \"a\"\n",
    )
    .unwrap();
    assert_eq!(v21.version.to_string(), "2.1");
    assert!(v21.draining);
    assert_eq!(v21.drain_reason.as_deref(), Some("host upgrade"));

    let not_draining_with_reason = parse(
        "envelope = \"2.1\"\ndraining = false\ndrain_reason = \"planned maintenance\"\n\
         [deployment]\nname = \"a\"\n",
    )
    .unwrap();
    assert!(!not_draining_with_reason.draining);
    assert_eq!(
        not_draining_with_reason.drain_reason.as_deref(),
        Some("planned maintenance")
    );

    // Reject invalid envelopes and drain reasons (including tabs and other control characters).
    assert!(parse("envelope = \"1.0\"\n[deployment]\n").is_err());
    assert!(parse("envelope = \"3.0\"\n[deployment]\n").is_err());
    assert!(parse("envelope = \"2.1\"\ndrain_reason = 42\n[deployment]\n").is_err());
    assert!(parse("envelope = \"2.1\"\ndrain_reason = \"   \"\n[deployment]\n").is_err());
    assert!(parse("envelope = \"2.1\"\ndrain_reason = \"a\\nb\"\n[deployment]\n").is_err());
    assert!(parse("envelope = \"2.1\"\ndrain_reason = \"a\\tb\"\n[deployment]\n").is_err());
    assert!(parse("envelope = \"2.1\"\ndrain_reason = \"a\\u0007b\"\n[deployment]\n").is_err());
    let too_long = "x".repeat(257);
    assert!(
        parse(&format!(
            "envelope = \"2.1\"\ndrain_reason = \"{too_long}\"\n[deployment]\n"
        ))
        .is_err()
    );

    let without_reason = envelope::drained("settings", None);
    assert!(without_reason.contains("settings hold `draining = true`:"));
    let with_reason = envelope::drained("settings", Some("upgrading host"));
    assert!(with_reason.contains("settings hold `draining = true` (upgrading host):"));
    let sanitized = envelope::drained("settings", Some("line1\nline2\tline3"));
    assert!(sanitized.contains("(line1 line2 line3)"));
    assert_eq!(envelope::sanitize_single_line(" \t\n\r "), "");
}

#[test]
fn release_pin_parsing() {
    let line = format!("v0.5.0-rc.1 {VALID_COMMIT} {VALID_SHA}");
    let pin = envelope::ReleasePin::parse(&line).unwrap();
    assert_eq!(pin.tag, "v0.5.0-rc.1");
    assert_eq!(pin.commit, VALID_COMMIT);
    assert_eq!(pin.sha256.hex(), VALID_SHA);
    assert_eq!(pin.to_string(), line);
    assert_eq!(
        envelope::ReleasePin::parse_file(&format!("{line}\n")).unwrap(),
        pin
    );

    // Serde deserialization (as used in `[deployment].release`).
    let table: toml::Table = toml::from_str(&format!("release = \"{line}\"\n")).unwrap();
    let deserialized: envelope::ReleasePin = table["release"].clone().try_into().unwrap();
    assert_eq!(deserialized, pin);

    for bad in [
        "",
        "v0.5.0 only_two",
        &format!("v0.5.0 {VALID_COMMIT} {VALID_SHA} extra"),
        &format!(".hidden {VALID_COMMIT} {VALID_SHA}"),
        &format!("-dash {VALID_COMMIT} {VALID_SHA}"),
        &format!("a/b {VALID_COMMIT} {VALID_SHA}"),
        &format!("v0.5.0 {} {VALID_SHA}", "A".repeat(40)),
        &format!("v0.5.0 short {VALID_SHA}"),
        &format!("v0.5.0 {VALID_COMMIT} short"),
    ] {
        assert!(
            envelope::ReleasePin::parse(bad).is_err(),
            "expected `{bad}` to be rejected"
        );
    }
}

#[test]
fn atomic_symlink_converge_and_regular_file_transition() {
    let dir = TestDir::new();
    let link = dir.path().join("sbin/pumpkin-admin");
    let target_a = dir.path().join("releases/v1/bin/pumpkin-admin");
    let target_b = dir.path().join("releases/v2/bin/pumpkin-admin");

    // Transition from an existing regular file (legacy install) to a symlink.
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::write(&link, b"legacy binary").unwrap();
    assert!(layout::converge_symlink(&link, &target_a).unwrap());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), target_a);

    // Idempotent when already pointing to the same target.
    assert!(!layout::converge_symlink(&link, &target_a).unwrap());

    // Atomic swap to a new target.
    assert!(layout::converge_symlink(&link, &target_b).unwrap());
    assert_eq!(fs::read_link(&link).unwrap(), target_b);

    // Replace a dangling symlink cleanly.
    let dangling = dir.path().join("sbin/dangling");
    symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
    assert!(layout::converge_symlink(&dangling, &target_a).unwrap());
    assert_eq!(fs::read_link(&dangling).unwrap(), target_a);

    // Refuse to replace a directory.
    let existing_dir = dir.path().join("sbin/a-dir");
    fs::create_dir(&existing_dir).unwrap();
    assert!(layout::converge_symlink(&existing_dir, &target_a).is_err());
}

#[test]
fn release_tag_of_and_is_executable_file() {
    let dir = TestDir::new();
    let releases = Path::new("/opt/pumpkin/releases");
    assert_eq!(
        layout::release_tag_of(
            Path::new("/opt/pumpkin/releases/v0.5.0/bin/pumpkin-admin"),
            releases
        ),
        Some("v0.5.0".to_owned())
    );
    assert_eq!(
        layout::release_tag_of(Path::new("/usr/local/sbin/pumpkin-admin"), releases),
        None
    );
    assert_eq!(
        layout::release_tag_of(
            Path::new("/opt/pumpkin/releases/v0.5.0/sbin/pumpkin-admin"),
            releases
        ),
        None
    );
    assert_eq!(
        layout::release_tag_of(
            Path::new("/opt/pumpkin/releases/.stage.123/bin/pumpkin-admin"),
            releases
        ),
        None
    );

    let exec_file = dir.path().join("bin-exec");
    fs::write(&exec_file, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&exec_file, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(layout::is_executable_file(&exec_file));

    let exec_link = dir.path().join("bin-link");
    symlink(&exec_file, &exec_link).unwrap();
    assert!(layout::is_executable_file(&exec_link));

    let plain_file = dir.path().join("plain");
    fs::write(&plain_file, b"data").unwrap();
    fs::set_permissions(&plain_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!layout::is_executable_file(&plain_file));

    let subdir = dir.path().join("subdir");
    fs::create_dir(&subdir).unwrap();
    assert!(!layout::is_executable_file(&subdir));
    assert!(!layout::is_executable_file(&dir.path().join("missing")));
}

#[test]
fn start_preflight_draining_fails_fast_without_orphan_dirs() {
    let dir = TestDir::new();
    let jobs_root = dir.path().join("home/jobs");
    let job_dir = jobs_root.join("20261207-000001-abcd1234");
    let runtime_root = dir.path().join("run/pumpkin");

    // Draining fails fast before creating any job or runtime directories.
    let err = preflight::check(&job_dir, "pumpkin", "repo", 1, 1, || {
        Some(envelope::drained("settings", Some("host upgrade")))
    })
    .unwrap_err();
    assert!(err.contains("host upgrade"));
    assert!(!jobs_root.exists());
    assert!(!runtime_root.exists());

    // Retrying an already-started job (via `started` receipt or `pumpkin` symlink) succeeds
    // without even consulting the drain check.
    fs::create_dir_all(&job_dir).unwrap();
    File::create(job_dir.join(preflight::STARTED)).unwrap();
    let decision = preflight::check(&job_dir, "pumpkin", "repo", 1, 1, || {
        panic!("drain check must not run for an already-started job");
    })
    .unwrap();
    assert_eq!(decision, preflight::Decision::AlreadyStarted);

    fs::remove_file(job_dir.join(preflight::STARTED)).unwrap();
    symlink("/opt/pumpkin/current/bin/pumpkin", job_dir.join("pumpkin")).unwrap();
    let decision = preflight::check(&job_dir, "pumpkin", "repo", 1, 1, || {
        panic!("drain check must not run when OWN symlink exists");
    })
    .unwrap();
    assert_eq!(decision, preflight::Decision::AlreadyStarted);

    let fresh_dir = jobs_root.join("20261207-000002-abcd1234");
    // Invalid request shape fails before calling drain.
    assert!(preflight::check(&fresh_dir, "pumpkin", "a/b", 1, 1, || panic!("drain")).is_err());
    assert!(preflight::check(&fresh_dir, "pumpkin", "repo", 2, 1, || panic!("drain")).is_err());

    // Active controller proceeds for a fresh job id.
    let decision = preflight::check(&fresh_dir, "pumpkin", "repo", 1, 1, || None).unwrap();
    assert_eq!(decision, preflight::Decision::Proceed);
    assert!(!fresh_dir.exists());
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
        layout::proc_exe_releases(&proc_dir, &releases),
        BTreeSet::from(["v0.2.0".to_owned(), "v0.4.0".to_owned()])
    );
}

#[test]
fn keep_three_pruning_protects_active_and_current_releases() {
    let dir = TestDir::new();
    let releases = dir.path().join("releases");
    fs::create_dir_all(&releases).unwrap();

    // Create 6 releases with distinct mtimes (r1 oldest .. r6 newest).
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
    // Leftover temp dirs to be swept.
    let stage_leftover = releases.join(format!("{}ab12cd", layout::STAGE_PREFIX));
    let removing_leftover = releases.join(format!("{}ef34gh", layout::REMOVING_PREFIX));
    fs::create_dir_all(&stage_leftover).unwrap();
    fs::create_dir_all(removing_leftover.join("release")).unwrap();

    // Protect r1 via current symlink, r2 via fake /proc/<pid>/exe, r3 via active job symlink.
    let current = dir.path().join("current");
    symlink("releases/v0.1.0", &current).unwrap();
    let proc_dir = dir.path().join("proc");
    fs::create_dir_all(proc_dir.join("1234")).unwrap();
    symlink(
        releases.join("v0.2.0/bin/pumpkin"),
        proc_dir.join("1234/exe"),
    )
    .unwrap();
    let home = dir.path().join("home");
    let runtime_jobs = dir.path().join("run/pumpkin");
    fs::create_dir_all(runtime_jobs.join("20261207-000001-abcd1234")).unwrap();
    fs::create_dir_all(home.join("jobs/20261207-000001-abcd1234")).unwrap();
    symlink(
        releases.join("v0.3.0/bin/pumpkin"),
        home.join("jobs/20261207-000001-abcd1234/pumpkin"),
    )
    .unwrap();

    let mut protected = BTreeSet::new();
    protected.extend(layout::current_release_tag(&current));
    protected.extend(layout::proc_exe_releases(&proc_dir, &releases));
    protected.extend(layout::active_job_releases(&home, &runtime_jobs, &releases));
    assert_eq!(
        protected,
        BTreeSet::from([
            "v0.1.0".to_owned(),
            "v0.2.0".to_owned(),
            "v0.3.0".to_owned(),
        ])
    );

    assert_eq!(layout::KEEP_RELEASES, 3);
    // With keep = 2, newest 2 (v0.6.0, v0.5.0) + protected (v0.1.0..v0.3.0) stay; v0.4.0 goes.
    let (removed, warnings) = layout::prune_releases_in(&releases, &protected, 2);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(removed, vec!["v0.4.0".to_owned()]);
    assert!(!releases.join("v0.4.0").exists());
    assert!(!stage_leftover.exists());
    assert!(!removing_leftover.exists());
    for kept in ["v0.1.0", "v0.2.0", "v0.3.0", "v0.5.0", "v0.6.0"] {
        assert!(releases.join(kept).is_dir(), "{kept} should be kept");
    }
}
