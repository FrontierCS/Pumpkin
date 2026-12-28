mod layout;

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aws::ParameterArn;
use host::{ADMIN, ReleasePin, Source, searchable, settings};
use process::{Bound, Environment, Run};
use stdx::Context as _;
use voice::{Exit, say};

use crate::ENVELOPES;
use crate::iam::HOST;

const OPT_DIR: &str = "/opt/pumpkin";
const RELEASES_DIR: &str = "/opt/pumpkin/releases";
const CURRENT_LINK: &str = "/opt/pumpkin/current";
const PUMPKIN_BIN: &str = "/usr/local/bin/pumpkin";
const LOCK_DIR: &str = "/var/lib/pumpkin";
const LOCK_FILE: &str = "/var/lib/pumpkin/release.lock";
const UNFINISHED_FILE: &str = "/var/lib/pumpkin/release.unfinished";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(6);
const EXTRACT_TIMEOUT: Duration = Duration::from_mins(2);
const INSTALL_TIMEOUT: Duration = Duration::from_mins(2);

pub fn install_links(exe: &Path) -> Result<bool, String> {
    let releases = Path::new(RELEASES_DIR);
    let Some(release) = layout::release_in(exe, releases) else {
        return Ok(false);
    };
    searchable(Path::new(OPT_DIR))?;
    searchable(releases)?;
    let dir = releases.join(release);
    File::open(&dir)
        .and_then(|dir| dir.set_modified(SystemTime::now()))
        .context(dir.display())?;
    converge_link(Path::new(ADMIN), &linked(install::File::PumpkinAdmin))?;
    converge_link(Path::new(PUMPKIN_BIN), &linked(install::File::Pumpkin))?;
    converge_link(Path::new(CURRENT_LINK), &dir)?;
    Ok(true)
}

fn linked(file: install::File) -> PathBuf {
    Path::new(CURRENT_LINK).join("bin").join(file.name())
}

/// Whether the last install finished, and was of the release in `dir`.
fn installed(dir: &Path) -> bool {
    let leads = |link: &str, to: &Path| fs::read_link(link).is_ok_and(|at| at == to);
    !Path::new(UNFINISHED_FILE).exists()
        && leads(CURRENT_LINK, dir)
        // An install by hand of a build that is no release puts its own file there.
        && leads(ADMIN, &linked(install::File::PumpkinAdmin))
}

fn converge_link(link: &Path, target: &Path) -> Result<(), String> {
    if layout::converge_symlink(link, target)? {
        say(format_args!(
            "linked {} -> {}",
            link.display(),
            target.display()
        ));
    }
    Ok(())
}

pub fn release(settings: &ParameterArn, install: &[OsString]) -> Result<Exit, String> {
    let _lock = acquire_lock()?;
    let source = Source::Parameter(settings.clone());
    let value = source.read(&HOST.settings)?;
    let named = format!("the controller's settings, {source},");
    let mut tables = settings::tables(&value, &named)?;
    let deployment = settings::deployment(&mut tables, &named, ENVELOPES)?;
    let Some(pin) = deployment.release else {
        return Ok(Exit::Success);
    };
    let releases = Path::new(RELEASES_DIR);
    let dir = releases.join(pin.sha256.hex());
    if !installed(&dir) {
        searchable(Path::new(OPT_DIR))?;
        searchable(releases)?;
        if !dir.exists() {
            stage_release("curl", releases, &dir, &pin)?;
        }
        File::create(UNFINISHED_FILE).context(UNFINISHED_FILE)?;
        handoff_install(&dir, install)?;
        fs::remove_file(UNFINISHED_FILE).context(UNFINISHED_FILE)?;
    }
    prune_releases();
    Ok(Exit::Success)
}

fn acquire_lock() -> Result<File, String> {
    fs::create_dir_all(LOCK_DIR).context(LOCK_DIR)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(LOCK_FILE)
        .context(LOCK_FILE)?;
    lock.lock().context(LOCK_FILE)?;
    Ok(lock)
}

fn stage_release(
    curl: &str,
    root: &Path,
    target_dir: &Path,
    pin: &ReleasePin,
) -> Result<(), String> {
    let stage = tempfile::Builder::new()
        .prefix(layout::STAGE_PREFIX)
        .tempdir_in(root)
        .context(root.display())?;
    let tarball = stage.path().join("pumpkin.tar.xz");
    // Without its query, which holds the signature of a signed link.
    let address = pin.url.split('?').next().unwrap_or_default();
    say(format_args!("downloading Pumpkin from {address}"));
    let mut curl = process::command(curl, Environment::Only(&["PATH"]));
    curl.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--tlsv1.2",
        "--connect-timeout",
        "30",
        "--max-time",
        "300",
        "--output",
    ])
    .arg(&tarball)
    .arg(&pin.url);
    process::run(&mut curl, Run::new(Bound::Within(DOWNLOAD_TIMEOUT)))
        .map_err(|failure| failure.to_string())?;
    let (actual, _) = controller_protocol::manifest::file_sha256(&tarball)?;
    if actual != pin.sha256 {
        return Err(format!(
            "{address} has SHA-256 {}, not {} pinned by settings",
            actual.hex(),
            pin.sha256.hex()
        ));
    }
    let unpacked = stage.path().join("release");
    fs::create_dir(&unpacked).context(unpacked.display())?;
    let mut tar = process::command("tar", Environment::Only(&["PATH"]));
    tar.args(["--extract", "--xz", "--no-same-owner", "--file"])
        .arg(&tarball)
        .arg("--directory")
        .arg(&unpacked);
    process::run(&mut tar, Run::new(Bound::Within(EXTRACT_TIMEOUT)))
        .map_err(|failure| failure.to_string())?;
    fs::set_permissions(&unpacked, fs::Permissions::from_mode(0o755))
        .context(unpacked.display())?;
    // A crash after the rename would otherwise leave cut-off files that later runs trust.
    host::ran("sync", &["--file-system", &unpacked.to_string_lossy()])?;
    fs::rename(&unpacked, target_dir).context(target_dir.display())?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .context(root.display())
}

fn handoff_install(release_dir: &Path, args: &[OsString]) -> Result<(), String> {
    let admin = release_dir
        .join("bin")
        .join(install::File::PumpkinAdmin.name());
    let mut install = process::command(&admin, Environment::Only(&["PATH"]));
    install.args(args);
    let output = process::run(&mut install, Run::new(Bound::Within(INSTALL_TIMEOUT)))
        .map_err(|failure| failure.to_string())?;
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        let line = line.trim_prefix("pumpkin: ");
        if !line.is_empty() {
            say(line);
        }
    }
    Ok(())
}

fn prune_releases() {
    let releases = Path::new(RELEASES_DIR);
    let mut protected = layout::proc_exe_releases(Path::new("/proc"), releases);
    if let Ok(current) = fs::read_link(CURRENT_LINK) {
        protected.extend(layout::release_in(&current, releases));
    }
    let (removed, warnings) = layout::prune_releases_in(releases, &protected);
    for warning in warnings {
        say(warning);
    }
    if !removed.is_empty() {
        say(format_args!("pruned old releases: {}", removed.join(", ")));
    }
}

#[cfg(test)]
mod tests {
    use test_support::TestDir;

    use super::*;

    #[test]
    fn an_archive_with_another_checksum_is_refused_and_not_kept() {
        let dir = TestDir::new();
        let curl = dir.path().join("curl");
        let script = "#!/bin/sh\nwhile [ \"$1\" != --output ]; do shift; done\necho > \"$2\"\n";
        fs::write(&curl, script).unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
        let releases = dir.path().join("releases");
        fs::create_dir(&releases).unwrap();
        let pinned = "0".repeat(64);
        let pin = format!("https://example.com/pumpkin.tar.xz?signature=signed {pinned}");
        let pin = ReleasePin::try_from(pin).unwrap();

        let curl = curl.to_str().unwrap();
        let said = stage_release(curl, &releases, &releases.join(&pinned), &pin).unwrap_err();
        assert!(said.contains(&pinned) && !said.contains("signed"), "{said}");
        assert_eq!(fs::read_dir(&releases).unwrap().count(), 0);
    }
}
