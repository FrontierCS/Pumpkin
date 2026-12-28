//! The launcher that a team commits beside its pin.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};

const COMMIT: &str = "1234567890123456789012345678901234567890";

/// A repository with the launcher and its pin, and a `curl` that gives the pinned release and
/// notes each download.
struct Team(tempfile::TempDir);

impl Team {
    fn new() -> Self {
        let team = Self(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap());
        let dir = team.0.path();
        for name in ["bin", "repo", "release/bin"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        let launcher = concat!(env!("CARGO_MANIFEST_DIR"), "/src/release/pumpkin");
        fs::copy(launcher, dir.join("repo/pumpkin")).unwrap();
        fs::write(dir.join("release/commit"), format!("{COMMIT}\n")).unwrap();
        team.script(
            "release/bin/pumpkin",
            r#"printf '%s\n' "$PUMPKIN_WORKSPACE" "$PUMPKIN_LAUNCHER" "$@""#,
        );
        team.script(
            "bin/curl",
            r#"echo "$@" >> "$DIR/downloads"
while [ "$1" != --output ]; do shift; done
cp "$DIR/archive" "$2""#,
        );
        let mut tar = Command::new("tar");
        tar.args(["--create", "--xz", "--file=archive", "--directory=release"]);
        let tarred = tar.args(["bin", "commit"]).current_dir(dir).status();
        assert!(tarred.unwrap().success());
        team.pin(COMMIT, &team.checksum());
        team
    }

    fn checksum(&self) -> String {
        let archive = self.0.path().join("archive");
        let sum = Command::new("sha256sum").arg(archive).output().unwrap();
        let sum = String::from_utf8(sum.stdout).unwrap();
        sum.split(' ').next().unwrap().to_owned()
    }

    fn script(&self, path: &str, text: &str) {
        let path = self.0.path().join(path);
        fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
    }

    fn pin(&self, commit: &str, checksum: &str) {
        let pin = format!("v1 {commit} {checksum}\n");
        fs::write(self.0.path().join("repo/.pumpkinversion"), pin).unwrap();
    }

    /// `./pumpkin check "a task.star"`, with `path` below the team's directory first on `PATH`.
    fn launcher(&self, path: &str) -> Command {
        let dir = self.0.path();
        let mut launcher = Command::new(dir.join("repo/pumpkin"));
        launcher
            .args(["check", "a task.star"])
            .env("PATH", dir.join(path))
            .env("HOME", dir.join("home"))
            .env("DIR", dir)
            .env_remove("XDG_CACHE_HOME")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        launcher
    }

    fn downloads(&self) -> Vec<String> {
        let downloads = fs::read_to_string(self.0.path().join("downloads")).unwrap();
        downloads.lines().map(str::to_owned).collect()
    }
}

const PATH: &str = "bin:/usr/bin:/bin";

fn refused(team: &Team) -> String {
    let output = team.launcher(PATH).output().unwrap();
    assert!(!output.status.success() && output.stdout.is_empty());
    String::from_utf8(output.stderr).unwrap()
}

fn printed(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn installs_the_pinned_release_once() {
    let team = Team::new();
    let repo = team.0.path().join("repo").display().to_string();
    for _ in 0..2 {
        let output = team.launcher(PATH).output().unwrap();
        assert_eq!(
            printed(&output),
            format!("{repo}/.pumpkin\n{repo}/pumpkin\ncheck\na task.star\n")
        );
    }
    let downloads = team.downloads();
    assert_eq!(downloads.len(), 1);
    let archive = format!(
        "{}/v1/pumpkin-v1-{}.tar.xz",
        install::RELEASES_BASE_URL,
        install::TARGET_TRIPLE
    );
    assert!(downloads[0].ends_with(&archive), "{downloads:?}");
    let ignored = fs::read_to_string(team.0.path().join("repo/.pumpkin/.gitignore"));
    assert_eq!(
        ignored.unwrap(),
        "*\n",
        "Git would take a team's run records"
    );
}

#[test]
fn installs_into_the_cache_that_the_environment_names() {
    let team = Team::new();
    let cache = team.0.path().join("cache");
    let mut launcher = team.launcher(PATH);
    printed(&launcher.env("XDG_CACHE_HOME", &cache).output().unwrap());
    assert!(cache.join("pumpkin").join(team.checksum()).exists());
}

#[test]
fn starts_that_overlap_share_one_download() {
    let team = Team::new();
    let starts: Vec<_> = (0..4)
        .map(|_| team.launcher(PATH).spawn().unwrap())
        .collect();
    for start in starts {
        printed(&start.wait_with_output().unwrap());
    }
    assert_eq!(team.downloads().len(), 1);
}

#[test]
fn refuses_an_archive_that_the_pin_does_not_name() {
    let team = Team::new();
    team.pin(COMMIT, &"0".repeat(64));
    // Nor does it keep the archive for the next start.
    for _ in 0..2 {
        let said = refused(&team);
        assert!(said.contains("checksum"), "{said}");
    }
}

#[test]
fn refuses_a_release_of_another_commit() {
    let team = Team::new();
    let other = "f".repeat(40);
    team.pin(&other, &team.checksum());
    let said = refused(&team);
    assert!(said.contains("the release at"), "{said}");
    assert!(said.contains("names commit"), "{said}");

    team.pin(COMMIT, &team.checksum());
    printed(&team.launcher(PATH).output().unwrap());
    team.pin(&other, &team.checksum());
    let said = refused(&team);
    assert!(said.contains("the cached release"), "{said}");
    assert!(said.contains("names commit"), "{said}");
}

#[test]
fn refuses_a_pin_that_is_missing_or_malformed() {
    let team = Team::new();
    let checksum = team.checksum();
    let pin = team.0.path().join("repo/.pumpkinversion");
    for (text, wrong) in [
        (
            format!("../v1 {COMMIT} {checksum}"),
            "unsupported release tag",
        ),
        (format!("v1 {checksum}"), "does not name a commit"),
        (format!("v1 {COMMIT}"), "no release checksum"),
        (format!("v1 {COMMIT} {COMMIT}"), "not a SHA-256 checksum"),
    ] {
        fs::write(&pin, text).unwrap();
        let said = refused(&team);
        assert!(said.contains(wrong), "{said}");
    }
    fs::remove_file(&pin).unwrap();
    let said = refused(&team);
    assert!(said.contains("there is no .pumpkinversion"), "{said}");
}

#[test]
fn names_the_packages_that_a_download_needs() {
    let team = Team::new();
    let bare = team.0.path().join("bare");
    fs::create_dir(&bare).unwrap();
    for name in ["sh", "uname", "dirname"] {
        symlink(Path::new("/usr/bin").join(name), bare.join(name)).unwrap();
    }
    let output = team.launcher("bare").output().unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(said.contains("apt-get install curl"), "{said}");
}
