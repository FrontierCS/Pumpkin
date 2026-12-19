use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::time::{Duration, SystemTime};

use test_support::TestDir;

const OWN: &str = "pumpkin";

#[path = "../../src/job/settings/envelope.rs"]
mod envelope;

#[path = "../../src/host/release/pin.rs"]
mod pin;

#[path = "../../src/host/release/layout.rs"]
mod layout;

#[path = "../../src/job/start/preflight.rs"]
mod preflight;

const VALID_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const VALID_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn settings_name_the_containerd_daemon_in_its_provider() {
    let mut settings: toml::Table = toml::from_str(
        "[buildkit]\nhost = \"unix:///run/buildkit/buildkitd.sock\"\n\n\
         [containerd]\nsocket = \"/run/containerd/containerd.sock\"\n\n\
         [providers.local.containerd]\n",
    )
    .unwrap();
    let refused = config::remove_unknown(&mut settings).unwrap_err();
    assert_eq!(
        refused,
        "the containerd daemon's `socket` and `namespace` belong in \
         `[providers.local.containerd]`, not `[containerd]`: move them there, and remove \
         `[containerd]`"
    );
}

#[test]
fn settings_envelope_and_drain() {
    assert_eq!(envelope::EC2.oldest.to_string(), "2.0");
    assert_eq!(envelope::EC2.newest.to_string(), "2.0");

    let parse = |text: &str| {
        let mut table: toml::Table = toml::from_str(text).unwrap();
        envelope::take(&mut table, "settings", envelope::EC2)
    };

    let active = parse("envelope = \"2.0\"\n[deployment]\nname = \"a\"\n").unwrap();
    assert_eq!(active.envelope.to_string(), "2.0");
    assert_eq!(active.drain, None);

    let bare_drain = parse("envelope = \"2.0\"\ndrain = {}\n[deployment]\nname = \"a\"\n").unwrap();
    assert_eq!(bare_drain.drain, Some(envelope::Drain { reason: None }));

    let with_reason = parse(
        "envelope = \"2.0\"\ndrain = { reason = \"  host upgrade  \" }\n\
         [deployment]\nname = \"a\"\n",
    )
    .unwrap();
    assert_eq!(
        with_reason
            .drain
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map(envelope::DrainReason::as_str),
        Some("host upgrade")
    );

    let future_minor = parse(
        "envelope = \"2.1\"\n[drain]\nreason = \"planned maintenance\"\n\
         [deployment]\nname = \"a\"\n",
    )
    .unwrap();
    assert!(matches!(
        future_minor.envelope,
        envelope::Envelope::Later { version, newest }
            if version.to_string() == "2.1" && newest.to_string() == "2.0"
    ));
    assert_eq!(
        future_minor
            .drain
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map(envelope::DrainReason::as_str),
        Some("planned maintenance")
    );

    let too_long = "x".repeat(257);
    for bad in [
        "envelope = \"1.0\"\n[deployment]\n",
        "envelope = \"3.0\"\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = true\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = \"host upgrade\"\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reasno = \"typo\" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = 42 }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"   \" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"a\\nb\" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"a\\tb\" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"a\\u0007b\" }\n[deployment]\n",
        &format!("envelope = \"2.0\"\ndrain = {{ reason = \"{too_long}\" }}\n[deployment]\n"),
    ] {
        assert!(parse(bad).is_err(), "expected `{bad}` to be rejected");
    }

    let without_reason = envelope::drained("settings", &envelope::Drain::default());
    assert!(without_reason.contains("settings hold `drain`:"));
    assert!(without_reason.contains("removed `drain`"));
    let reason_drain = with_reason.drain.unwrap();
    let with_reason_msg = envelope::drained("settings", &reason_drain);
    assert!(with_reason_msg.contains("settings hold `drain` (host upgrade):"));
}

#[test]
fn each_deployment_versions_its_settings() {
    let taken = |envelope: &str, envelopes| {
        let text = format!("envelope = \"{envelope}\"\n[deployment]\nname = \"a\"\n");
        let mut table: toml::Table = toml::from_str(&text).unwrap();
        envelope::take(&mut table, "the settings", envelopes).map(|taken| taken.envelope)
    };
    assert_eq!(
        taken("3.0", envelope::CONTAINERD).unwrap().to_string(),
        "3.0"
    );
    assert_eq!(
        taken("3.0", envelope::EC2).unwrap_err(),
        "the settings are of deploy/aws's envelope 3.0, a major that this release, which takes \
         2.x from 2.0, doesn't know: raise `.pumpkinversion`, or run the `pumpkin-admin`, of a \
         release that takes 3.x"
    );
    assert_eq!(
        taken("2.0", envelope::CONTAINERD).unwrap_err(),
        "the settings are of deploy/containerd's envelope 2.0, older than this release takes, \
         3.x from 3.0: the controller's admin upgrades the controller to this release, settings \
         and all, as deploy/containerd's README says; until then, a member may keep a \
         `.pumpkinversion` of a release that takes 2.x"
    );
}

#[test]
fn release_pin_parsing() {
    let line = format!("v0.5.0-rc.1 {VALID_COMMIT} {VALID_SHA}");
    let pin = pin::ReleasePin::parse(&line).unwrap();
    assert_eq!(pin.tag(), "v0.5.0-rc.1");
    assert_eq!(pin.commit(), VALID_COMMIT);
    assert_eq!(pin.sha256().hex(), VALID_SHA);
    assert_eq!(pin.to_string(), line);
    assert_eq!(
        pin::ReleasePin::parse_file(&format!("{line}\n")).unwrap(),
        pin
    );

    let table: toml::Table = toml::from_str(&format!("release = \"{line}\"\n")).unwrap();
    let deserialized: pin::ReleasePin = table["release"].clone().try_into().unwrap();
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
            pin::ReleasePin::parse(bad).is_err(),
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

    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::write(&link, b"a regular file").unwrap();
    assert!(layout::converge_symlink(&link, &target_a).unwrap());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), target_a);

    assert!(!layout::converge_symlink(&link, &target_a).unwrap());

    assert!(layout::converge_symlink(&link, &target_b).unwrap());
    assert_eq!(fs::read_link(&link).unwrap(), target_b);

    let dangling = dir.path().join("sbin/dangling");
    symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
    assert!(layout::converge_symlink(&dangling, &target_a).unwrap());
    assert_eq!(fs::read_link(&dangling).unwrap(), target_a);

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
fn start_preflight_checks_retries_and_shape() {
    let dir = TestDir::new();
    let jobs_root = dir.path().join("home/jobs");
    let job_dir = jobs_root.join("20261207-000001-abcd1234");

    assert_eq!(
        preflight::check(&job_dir, "repo", true).unwrap(),
        preflight::Decision::Proceed
    );
    assert!(!jobs_root.exists());

    assert!(preflight::check(&job_dir, "a/b", true).is_err());
    assert!(preflight::check(&job_dir, "repo", false).is_err());
    assert!(!jobs_root.exists());

    fs::create_dir_all(&job_dir).unwrap();
    File::create(job_dir.join(preflight::STARTED)).unwrap();
    assert_eq!(
        preflight::check(&job_dir, "repo", true).unwrap(),
        preflight::Decision::AlreadyStarted
    );

    fs::remove_file(job_dir.join(preflight::STARTED)).unwrap();
    symlink("/opt/pumpkin/current/bin/pumpkin", job_dir.join(OWN)).unwrap();
    assert_eq!(
        preflight::check(&job_dir, "repo", true).unwrap(),
        preflight::Decision::AlreadyStarted
    );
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
    let stage_leftover = releases.join(format!("{}ab12cd", layout::STAGE_PREFIX));
    let removing_leftover = releases.join(format!("{}ef34gh", layout::REMOVING_PREFIX));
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
    let jobs_dir = dir.path().join("home/jobs");
    let runtime_jobs = dir.path().join("run/pumpkin");
    fs::create_dir_all(runtime_jobs.join("20261207-000001-abcd1234")).unwrap();
    fs::create_dir_all(jobs_dir.join("20261207-000001-abcd1234")).unwrap();
    symlink(
        releases.join("v0.3.0/bin/pumpkin"),
        jobs_dir.join("20261207-000001-abcd1234").join(OWN),
    )
    .unwrap();

    let mut protected = BTreeSet::new();
    protected.extend(layout::current_release_tag(&current));
    protected.extend(layout::proc_exe_releases(&proc_dir, &releases));
    protected.extend(layout::active_job_releases(
        &jobs_dir,
        &runtime_jobs,
        OWN,
        &releases,
    ));
    assert_eq!(
        protected,
        BTreeSet::from([
            "v0.1.0".to_owned(),
            "v0.2.0".to_owned(),
            "v0.3.0".to_owned(),
        ])
    );

    assert_eq!(layout::KEEP_RELEASES, 3);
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
