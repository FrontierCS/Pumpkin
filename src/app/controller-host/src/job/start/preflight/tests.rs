use std::fs::{self, File};
use std::os::unix::fs::symlink;

use test_support::TestDir;

use super::*;

#[test]
fn start_preflight_checks_retries_and_shape() {
    let dir = TestDir::new();
    let jobs_root = dir.path().join("home/jobs");
    let job_dir = jobs_root.join("20261207-000001-abcd1234");

    assert_eq!(check(&job_dir, "repo", true).unwrap(), Decision::Proceed);
    assert!(!jobs_root.exists());

    assert!(check(&job_dir, "a/b", true).is_err());
    assert!(check(&job_dir, "repo", false).is_err());
    assert!(!jobs_root.exists());

    fs::create_dir_all(&job_dir).unwrap();
    File::create(job_dir.join(STARTED)).unwrap();
    assert_eq!(
        check(&job_dir, "repo", true).unwrap(),
        Decision::AlreadyStarted
    );

    fs::remove_file(job_dir.join(STARTED)).unwrap();
    symlink("/opt/pumpkin/current/bin/pumpkin", job_dir.join(OWN)).unwrap();
    assert_eq!(
        check(&job_dir, "repo", true).unwrap(),
        Decision::AlreadyStarted
    );
}
