#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

#[expect(dead_code, reason = "the tests use only the digest")]
#[path = "../build/files.rs"]
mod files;

use std::env;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use embedded::Embedded;

const CHILD: &str = "EMBEDDED_TEST_CHILD";

#[test]
fn child() {
    match env::var(CHILD).as_deref() {
        Ok("use") => drop(embedded::path(Embedded::Sandboxd).unwrap()),
        Ok("prune") => embedded::prune().unwrap(),
        _ => {}
    }
}

fn spawned(action: &str, cache: &Path) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", "child", "--quiet"])
        .env(CHILD, action)
        .env("XDG_CACHE_HOME", cache)
        .stdout(Stdio::null());
    command
}

fn ran(action: &str, cache: &Path) {
    assert!(spawned(action, cache).status().unwrap().success());
}

fn extracted(cache: &Path) -> PathBuf {
    let entries = fs::read_dir(cache.join("pumpkin/install")).unwrap();
    let mut dirs = entries.map(|entry| entry.unwrap().path());
    dirs.find(|path| path.file_name().unwrap().len() == 64)
        .unwrap()
}

#[test]
fn digest() {
    let digest = |name: &str, mode: u32, bytes: &[u8]| {
        files::digest(&[(name, mode, bytes), ("b", 0o444, b"b")])
    };
    let first = digest("a", 0o555, b"a");
    assert_eq!(first, digest("a", 0o555, b"a"));
    for other in [
        digest("c", 0o555, b"a"),
        digest("a", 0o444, b"a"),
        digest("a", 0o555, b"c"),
        files::digest(&[("a", 0o555, b"ab"), ("b", 0o444, b"")]),
    ] {
        assert_ne!(first, other);
    }
}

#[test]
fn extracted_once_and_repaired() {
    let cache = tempfile::tempdir().unwrap();
    ran("use", cache.path());
    let dir = extracted(cache.path());
    let inode = fs::metadata(dir.join("sandboxd")).unwrap().ino();
    ran("use", cache.path());
    assert_eq!(fs::metadata(dir.join("sandboxd")).unwrap().ino(), inode);
    let helper = dir.join("pumpkin-modal.py");
    let bytes = fs::read(&helper).unwrap();
    fs::set_permissions(&helper, Permissions::from_mode(0o644)).unwrap();
    fs::write(&helper, vec![b'#'; bytes.len()]).unwrap();
    ran("use", cache.path());
    assert_eq!(fs::read(&helper).unwrap(), bytes);
}

#[test]
fn prune_keeps_a_held_directory() {
    let cache = tempfile::tempdir().unwrap();
    let parent = cache.path().join("pumpkin/install");
    let digest = "a".repeat(64);
    let dir = parent.join(&digest);
    fs::create_dir_all(&dir).unwrap();
    let lock = File::create(parent.join(format!("{digest}.lock"))).unwrap();
    lock.lock_shared().unwrap();
    let unused = SystemTime::now() - Duration::from_hours(24 * 15);
    File::open(&dir).unwrap().set_modified(unused).unwrap();
    ran("prune", cache.path());
    assert!(dir.exists());
    drop(lock);
    ran("prune", cache.path());
    assert!(!dir.exists());
}
