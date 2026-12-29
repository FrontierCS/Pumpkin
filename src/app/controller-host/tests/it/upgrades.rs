use std::fs::{self, File};
use std::os::unix::fs::symlink;

use host::{ReleasePin, settings};
use test_support::TestDir;

const OWN: &str = "pumpkin";

#[path = "../../src/job/start/preflight.rs"]
mod preflight;

const VALID_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const VALID_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn settings_of_another_major_or_with_a_wrong_drain_are_refused() {
    let drain = |text: &str| settings::read(text).map(|settings| settings.drain.is_some());
    assert_eq!(drain("envelope = \"4.0\""), Ok(false));
    assert_eq!(drain("envelope = \"4.1\"\ndrain = {}"), Ok(true));
    for wrong in [
        "",
        "envelope = \"3.0\"",
        "envelope = \"5.0\"",
        "envelope = \"4.0\"\ndrain = true",
        "envelope = \"4.0\"\ndrain = { reasno = \"typo\" }",
    ] {
        assert!(drain(wrong).is_err(), "{wrong}");
    }
}

#[test]
fn a_pin_is_an_https_url_and_a_checksum() {
    let url = "https://example.com/pumpkin.tar.xz?signature=a%2Fb&expires=1";
    let pin = ReleasePin::try_from(format!("{url} {VALID_SHA}")).unwrap();
    assert_eq!((&*pin.url, pin.sha256.hex()), (url, VALID_SHA));
    for wrong in [
        format!("v0.5.0 {VALID_COMMIT} {VALID_SHA}"),
        format!("http://example.com/pumpkin.tar.xz {VALID_SHA}"),
        format!("{url} {VALID_SHA} more"),
        url.to_owned(),
    ] {
        assert!(ReleasePin::try_from(wrong.clone()).is_err(), "{wrong}");
    }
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
