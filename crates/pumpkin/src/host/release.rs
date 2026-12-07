//! In-place release synchronization for EC2 controllers (`pumpkin-admin release`).
//!
//! Releases live under `/opt/pumpkin/releases/<tag>/`, with `/opt/pumpkin/current` pointing
//! atomically to `releases/<tag>`. On a pin change, `release` downloads, verifies, and stages the
//! target release, then hands off to the new binary's `pumpkin-admin install ec2` so the new
//! release validates the settings envelope before flipping `/opt/pumpkin/current`.

mod layout;

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::time::{Duration, SystemTime};

use stdx::Context as _;
use stdx::process::{Bound, Echo, Environment, Run};

use super::Target;
use crate::cli::Exit;
use crate::iam::HOST;
use crate::job::ReleasePin;
use crate::{say, whole};

const OPT_DIR: &str = "/opt/pumpkin";
const RELEASES_DIR: &str = "/opt/pumpkin/releases";
const CURRENT_LINK: &str = "/opt/pumpkin/current";
const PUMPKIN_BIN: &str = "/usr/local/bin/pumpkin";
const LOCK_DIR: &str = "/var/lib/pumpkin";
const LOCK_FILE: &str = "/var/lib/pumpkin/release.lock";
const CONVERGED_PIN_FILE: &str = "/var/lib/pumpkin/release.pin";
const PIN_FILE: &str = ".pin";
const COMMIT_FILE: &str = "commit";

const RELEASES_BASE_URL: &str = "https://github.com/FrontierCS/Pumpkin/releases/download";
const TARGET_TRIPLE: &str = "x86_64-unknown-linux-musl";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(6);
const EXTRACT_TIMEOUT: Duration = Duration::from_mins(2);
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_TIMEOUT: Duration = Duration::from_mins(2);

/// Installs `exe` into the host paths. When `exe` lives under `/opt/pumpkin/releases/<tag>/bin/`,
/// atomically converges `/opt/pumpkin/current` and the `/usr/local/{bin,sbin}` symlinks; otherwise
/// copies `exe` whole to `ADMIN` as before.
pub(super) fn install_binaries(exe: &Path) -> Result<(), String> {
    let root = Path::new(RELEASES_DIR);
    let Some(tag) = layout::release_tag_of(exe, root) else {
        let bytes = fs::read(exe).context(exe.display())?;
        super::wrote(Path::new(super::ADMIN), &bytes, 0o755)?;
        return Ok(());
    };
    super::searchable(Path::new(OPT_DIR))?;
    super::searchable(root)?;
    let dir = root.join(&tag);
    File::open(&dir)
        .and_then(|dir| dir.set_modified(SystemTime::now()))
        .context(dir.display())?;
    let current = Path::new(CURRENT_LINK);
    converge_link(current, &Path::new("releases").join(&tag))?;
    converge_link(
        Path::new(super::ADMIN),
        &current.join("bin").join(install::File::PumpkinAdmin.name()),
    )?;
    converge_link(
        Path::new(PUMPKIN_BIN),
        &current.join("bin").join(install::File::Pumpkin.name()),
    )?;
    Ok(())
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

/// Records the converged release pin after `install` finishes binaries, units, and `sshd`, so a
/// partial `handoff_install` retries on the next sync instead of taking the fast path.
pub(super) fn mark_converged(exe: &Path) -> Result<(), String> {
    let root = Path::new(RELEASES_DIR);
    let Some(tag) = layout::release_tag_of(exe, root) else {
        return Ok(());
    };
    let pin_path = root.join(&tag).join(PIN_FILE);
    let text = match fs::read_to_string(&pin_path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context(pin_path.display()),
    };
    let pin = ReleasePin::parse_file(&text).context(pin_path.display())?;
    fs::create_dir_all(LOCK_DIR).context(LOCK_DIR)?;
    whole::converge(
        Path::new(CONVERGED_PIN_FILE),
        format!("{pin}\n").as_bytes(),
        0o644,
    )?;
    Ok(())
}

/// Syncs the controller's release to the pin in `[deployment].release`, if set.
pub(crate) fn release() -> Result<Exit, String> {
    if !rustix::process::geteuid().is_root() {
        return Err(
            "this `pumpkin-admin release` doesn't run as root: run it as root, as with sudo"
                .to_owned(),
        );
    }
    let _lock = acquire_lock()?;
    let target = super::target()?;
    let Target::Ec2 { ref settings } = target else {
        return Err(
            "`pumpkin-admin release` syncs releases only on an EC2 controller, not containerd"
                .to_owned(),
        );
    };
    let source = target.settings();
    let value = source.read(&HOST.settings)?;
    let named = format!("the controller's settings, {source},");
    let mut tables = crate::job::settings_tables(&value, &named)?;
    let (_, deployment) = crate::job::deployment(&mut tables, &named)?;
    let Some(pin) = deployment.release else {
        return Ok(Exit::Success);
    };
    if is_converged(&pin) {
        prune_releases();
        return Ok(Exit::Success);
    }
    super::searchable(Path::new(OPT_DIR))?;
    super::searchable(Path::new(RELEASES_DIR))?;
    let release_dir = Path::new(RELEASES_DIR).join(&pin.tag);
    ensure_release(&release_dir, &pin)?;
    handoff_install(&release_dir, settings.as_str())?;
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

fn is_converged(pin: &ReleasePin) -> bool {
    let current = Path::new(CURRENT_LINK);
    let admin_target = current.join("bin").join(install::File::PumpkinAdmin.name());
    let pumpkin_target = current.join("bin").join(install::File::Pumpkin.name());
    matches_pin(current, pin)
        && layout::current_release_tag(current).as_deref() == Some(pin.tag.as_str())
        && matches_pin_file(Path::new(CONVERGED_PIN_FILE), pin)
        && layout::is_executable_file(&admin_target)
        && layout::is_executable_file(&pumpkin_target)
        && symlink_points_to(Path::new(super::ADMIN), &admin_target)
        && symlink_points_to(Path::new(PUMPKIN_BIN), &pumpkin_target)
}

fn symlink_points_to(link: &Path, expected: &Path) -> bool {
    fs::read_link(link).is_ok_and(|target| target == expected)
}

fn matches_pin(dir: &Path, expected: &ReleasePin) -> bool {
    matches_pin_file(&dir.join(PIN_FILE), expected)
}

fn matches_pin_file(path: &Path, expected: &ReleasePin) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    ReleasePin::parse_file(&text).is_ok_and(|found| found == *expected)
}

fn verified_release(dir: &Path, pin: &ReleasePin) -> bool {
    if !matches_pin(dir, pin) {
        return false;
    }
    let Ok(commit) = fs::read_to_string(dir.join(COMMIT_FILE)) else {
        return false;
    };
    if commit.trim() != pin.commit {
        return false;
    }
    let bin = dir.join("bin");
    layout::is_executable_file(&bin.join(install::File::Pumpkin.name()))
        && layout::is_executable_file(&bin.join(install::File::PumpkinAdmin.name()))
}

fn ensure_release(target_dir: &Path, pin: &ReleasePin) -> Result<(), String> {
    let root = Path::new(RELEASES_DIR);
    match fs::symlink_metadata(target_dir) {
        Ok(meta) => {
            if meta.is_dir() && verified_release(target_dir, pin) {
                return Ok(());
            }
            let in_use = active_protected();
            if in_use.contains(&pin.tag) {
                return Err(format!(
                    "{} exists with a different pin and is currently in use: refusing to overwrite",
                    target_dir.display()
                ));
            }
            if meta.is_dir() {
                layout::remove_dir_aside(root, target_dir)?;
            } else {
                fs::remove_file(target_dir).context(target_dir.display())?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context(target_dir.display()),
    }
    stage_release(root, target_dir, pin)
}

fn stage_release(root: &Path, target_dir: &Path, pin: &ReleasePin) -> Result<(), String> {
    let stage = tempfile::Builder::new()
        .prefix(layout::STAGE_PREFIX)
        .tempdir_in(root)
        .context(root.display())?;
    let tarball = stage.path().join("pumpkin.tar.xz");
    let url = format!(
        "{RELEASES_BASE_URL}/{tag}/pumpkin-{tag}-{TARGET_TRIPLE}.tar.xz",
        tag = pin.tag
    );
    say(format_args!(
        "downloading Pumpkin {} ({})",
        pin.tag, pin.commit
    ));
    let mut curl = stdx::process::command("curl", Environment::Only(&["PATH"]));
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
    .arg(&url);
    stdx::process::run(
        &mut curl,
        Run::new(Bound::Within(DOWNLOAD_TIMEOUT), Echo::Silent),
    )
    .map_err(|failure| failure.to_string())?;
    let (actual, _) = crate::manifest::file_sha256(&tarball)?;
    if actual != pin.sha256 {
        return Err(format!(
            "{url} has SHA-256 {}, not {} pinned by settings",
            actual.hex(),
            pin.sha256.hex()
        ));
    }
    let unpacked = stage.path().join("release");
    fs::create_dir(&unpacked).context(unpacked.display())?;
    let mut tar = stdx::process::command("tar", Environment::Only(&["PATH"]));
    tar.args(["--extract", "--xz", "--no-same-owner", "--file"])
        .arg(&tarball)
        .arg("--directory")
        .arg(&unpacked);
    stdx::process::run(
        &mut tar,
        Run::new(Bound::Within(EXTRACT_TIMEOUT), Echo::Silent),
    )
    .map_err(|failure| failure.to_string())?;
    fs::set_permissions(&unpacked, fs::Permissions::from_mode(0o755))
        .context(unpacked.display())?;
    verify_unpacked(&unpacked, pin)?;
    whole::replace(
        &unpacked.join(PIN_FILE),
        format!("{pin}\n").as_bytes(),
        0o644,
    )?;
    fs::rename(&unpacked, target_dir).context(target_dir.display())?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .context(root.display())
}

fn verify_unpacked(unpacked: &Path, pin: &ReleasePin) -> Result<(), String> {
    let commit_path = unpacked.join(COMMIT_FILE);
    let commit = fs::read_to_string(&commit_path).context(commit_path.display())?;
    if commit.trim() != pin.commit {
        return Err(format!(
            "release {} names commit `{}`, not `{}`",
            pin.tag,
            commit.trim().escape_debug(),
            pin.commit
        ));
    }
    let bin = unpacked.join("bin");
    let pumpkin = bin.join(install::File::Pumpkin.name());
    let admin = bin.join(install::File::PumpkinAdmin.name());
    for file in [&pumpkin, &admin] {
        if !layout::is_executable_file(file) {
            return Err(format!(
                "release {} lacks an executable {}",
                pin.tag,
                file.display()
            ));
        }
    }
    let mut check = stdx::process::command(&admin, Environment::Only(&["PATH"]));
    check.arg("--version");
    stdx::process::run(
        &mut check,
        Run::new(Bound::Within(VERSION_TIMEOUT), Echo::Silent),
    )
    .map_err(|failure| format!("release {} failed `--version`: {failure}", pin.tag))?;
    Ok(())
}

fn handoff_install(release_dir: &Path, settings_arn: &str) -> Result<(), String> {
    let admin = release_dir
        .join("bin")
        .join(install::File::PumpkinAdmin.name());
    let mut install = stdx::process::command(&admin, Environment::Only(&["PATH"]));
    install.args(["install", "ec2", "--settings", settings_arn]);
    let output = stdx::process::run(
        &mut install,
        Run::new(Bound::Within(INSTALL_TIMEOUT), Echo::Silent),
    )
    .map_err(|failure| failure.to_string())?;
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        let line = line.strip_prefix("pumpkin: ").unwrap_or(line);
        if !line.is_empty() {
            say(line);
        }
    }
    Ok(())
}

fn active_protected() -> BTreeSet<String> {
    let releases_dir = Path::new(RELEASES_DIR);
    let mut protected = layout::proc_exe_releases(Path::new("/proc"), releases_dir);
    if let Some(tag) = layout::current_release_tag(Path::new(CURRENT_LINK)) {
        protected.insert(tag);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(tag) = layout::release_tag_in(&exe, releases_dir)
    {
        protected.insert(tag);
    }
    if let Ok(Some(passwd)) = super::user_passwd() {
        let runtime_jobs = Path::new("/run/user")
            .join(passwd.uid.to_string())
            .join("pumpkin");
        protected.extend(layout::active_job_releases(
            &passwd.home,
            &runtime_jobs,
            releases_dir,
        ));
    }
    protected
}

fn prune_releases() {
    let protected = active_protected();
    let (removed, warnings) =
        layout::prune_releases_in(Path::new(RELEASES_DIR), &protected, layout::KEEP_RELEASES);
    for warning in warnings {
        say(warning);
    }
    if !removed.is_empty() {
        say(format_args!("pruned old releases: {}", removed.join(", ")));
    }
}
