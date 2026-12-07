//! Controller host installation (`pumpkin-admin install`).
//!
//! Converges as root: creates the lingering controller user, installs [`ADMIN`], writes the host
//! file ([`mod@file`]), systemd units (boot reap, member key sync, and EC2 idle stop), and `sshd`
//! drop-ins. Writes files only when changed and reloads only affected units.

mod boot;
mod file;
mod gateway_ports;
mod idle;
mod members;

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use std::{fs, io};

pub(crate) use boot::boot_all;
pub(crate) use file::{Kind, Target, target};
use gateway_ports::GATEWAY_PORTS;
pub(crate) use idle::idle;
pub(crate) use members::members;
use stdx::Context as _;
use stdx::process::{Bound, Echo, Environment, Failure, Run};

use crate::cli::Exit;
use crate::controller::USER;
use crate::{say, whole};

const ADMIN: &str = "/usr/local/sbin/pumpkin-admin";

// `/bin/sh -c` skips user startup files so jobs cannot hook forced SSH commands.
const SHELL: &str = "/bin/sh";

// Fixed UID (after Ubuntu's 1000) preserves home volume ownership across host replacements.
const UID: u32 = 1001;

const UNITS_DIR: &str = "/etc/systemd/system";

const BOOT_UNIT: &str = crate::job::BOOT_UNIT;

const IDLE_TIMER: &str = "pumpkin-idle.timer";

const MEMBERS_TIMER: &str = "pumpkin-members.timer";

const UNITS: [(&str, &str); 3] = [
    (BOOT_UNIT, include_str!("host/pumpkin-boot.service")),
    (
        "pumpkin-members.service",
        include_str!("host/pumpkin-members.service"),
    ),
    (MEMBERS_TIMER, include_str!("host/pumpkin-members.timer")),
];

const IDLE_UNITS: [(&str, &str); 2] = [
    (
        "pumpkin-idle.service",
        include_str!("host/pumpkin-idle.service"),
    ),
    (IDLE_TIMER, include_str!("host/pumpkin-idle.timer")),
];

const ENABLED: [&str; 2] = [BOOT_UNIT, MEMBERS_TIMER];

const STARTED: [&str; 1] = [MEMBERS_TIMER];

const SSHD_DIR: &str = "/etc/ssh/sshd_config.d";

const SSHD: [(&str, &str); 2] = [
    (
        "00-pumpkin-keepalive.conf",
        include_str!("host/00-pumpkin-keepalive.conf"),
    ),
    (
        "10-pumpkin-members.conf",
        include_str!("host/10-pumpkin-members.conf"),
    ),
];

// Exceeds systemd's default 90 s unit start timeout.
const SYSTEM_TIMEOUT: Duration = Duration::from_mins(2);

/// Converges host software for `target` as root; copies member keys first so invalid settings
/// change nothing.
pub(crate) fn install(target: &Target) -> Result<Exit, String> {
    if !rustix::process::geteuid().is_root() {
        return Err(
            "this `pumpkin-admin install` doesn't run as root: run it as root, as with sudo"
                .to_owned(),
        );
    }
    if target.checks_gateway_ports() {
        ports()?;
    }
    members::copy(&target.settings())?;
    file::write(target)?;
    user()?;
    let exe = crate::workspace::exe("expected the `pumpkin-admin` to install")?;
    let bytes = fs::read(&exe).context(exe.display())?;
    wrote(Path::new(ADMIN), &bytes, 0o755)?;
    let units: Vec<(&str, &str)> = if target.idles() {
        [&UNITS[..], &IDLE_UNITS[..]].concat()
    } else {
        UNITS.to_vec()
    };
    let mut changed = false;
    for &(file, text) in &units {
        changed |= wrote(
            &Path::new(UNITS_DIR).join(file),
            fill(text).as_bytes(),
            0o644,
        )?;
    }
    let names: Vec<&str> = units.iter().map(|&(unit, _)| unit).collect();
    let idle = target.idles().then_some(IDLE_TIMER);
    let enabled: Vec<&str> = ENABLED.into_iter().chain(idle).collect();
    let started: Vec<&str> = STARTED.into_iter().chain(idle).collect();
    self::units(&names, changed, &enabled, &started)?;
    let mut written = Vec::new();
    for (file, text) in SSHD {
        let path = Path::new(SSHD_DIR).join(file);
        let before = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context(path.display()),
        };
        if wrote(&path, fill(text).as_bytes(), 0o644)? {
            written.push((path, before));
        }
    }
    if written.is_empty() {
        return Ok(Exit::Success);
    }
    // `ssh.service` validates config before reload; restore previous drop-ins if reload fails.
    if let Err(error) = systemctl(&["try-reload-or-restart", "ssh.service"]) {
        for (path, before) in &written {
            match before {
                Some(bytes) => whole::replace(path, bytes, 0o644)?,
                None => fs::remove_file(path).context(path.display())?,
            }
        }
        return Err(format!(
            "{error}: `sshd` runs without the drop-ins that the install wrote, and the install \
             put back the ones it replaced"
        ));
    }
    Ok(Exit::Success)
}

const PORT_RANGE: &str = "/proc/sys/net/ipv4/ip_local_port_range";

fn ports() -> Result<(), String> {
    let text = fs::read_to_string(PORT_RANGE).context(PORT_RANGE)?;
    let mut bounds = text.split_whitespace().map(str::parse::<u16>);
    let within = match (bounds.next(), bounds.next(), bounds.next()) {
        (Some(Ok(first)), Some(Ok(last)), None) => {
            GATEWAY_PORTS.contains(&first) && GATEWAY_PORTS.contains(&last)
        }
        _ => false,
    };
    if !within {
        return Err(format!(
            "the host's ephemeral ports, `{}` in {PORT_RANGE}, aren't within {}-{}, which the \
             deployment admits to the gateway from the sandboxes: set them within it, as \
             Linux's default is",
            text.trim(),
            GATEWAY_PORTS.start(),
            GATEWAY_PORTS.end()
        ));
    }
    Ok(())
}

fn fill(text: &str) -> String {
    (text.replace("@ADMIN@", ADMIN).replace("@USER@", USER)).replace("@MEMBERS@", members::MEMBERS)
}

fn wrote(path: &Path, bytes: &[u8], mode: u32) -> Result<bool, String> {
    let wrote = whole::converge(path, bytes, mode)?;
    if wrote {
        say(format_args!("wrote {}", path.display()));
    }
    Ok(wrote)
}

fn searchable(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).context(dir.display())?;
    let mode = fs::metadata(dir)
        .context(dir.display())?
        .permissions()
        .mode();
    if mode & 0o7777 != 0o755 {
        let set = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        set.context(dir.display())?;
        say(format_args!("made {} 0755", dir.display()));
    }
    Ok(())
}

fn user() -> Result<(), String> {
    let added = getent("passwd", USER)?.is_none();
    if added {
        let uid = format!("--uid={UID}");
        let shell = format!("--shell={SHELL}");
        let group_arg = if getent("group", USER)?.is_some() {
            format!("--gid={USER}")
        } else {
            "--user-group".to_owned()
        };
        let args = ["--create-home", group_arg.as_str(), &uid, &shell, USER];
        ran("useradd", &args)?;
        say(format_args!("added the user {USER}"));
    }
    let entry = getent("passwd", USER)?.unwrap_or_default();
    // name:password:UID:GID:GECOS:home:shell, as passwd(5) says.
    let fields: Vec<&str> = entry.trim_end().split(':').collect();
    let parsed = match fields[..] {
        [_, _, uid, gid, _, home, shell] => (uid.parse::<u32>().ok())
            .zip(gid.parse::<u32>().ok())
            .map(|(uid, gid)| (uid, gid, home, shell)),
        _ => None,
    };
    let Some((uid, gid, home, shell)) = parsed else {
        return Err(format!(
            "`getent passwd {USER}` gives `{}`: expected an entry of passwd(5), 7 fields with a \
             numeric UID and GID",
            entry.trim_end().escape_debug()
        ));
    };
    if !added && shell != SHELL {
        ran("usermod", &[&format!("--shell={SHELL}"), USER])?;
        say(format_args!("made {SHELL} the shell of {USER}"));
    }
    // `useradd` leaves an existing home mount point owned by root.
    let home = Path::new(home);
    if fs::metadata(home).context(home.display())?.uid() != uid {
        chown(home, Some(uid), Some(gid)).context(home.display())?;
        say(format_args!("gave {} to {USER}", home.display()));
    }
    ensure_engine_scratch(uid, gid)?;
    let linger = Path::new("/var/lib/systemd/linger").join(USER);
    if !linger.try_exists().context(linger.display())? {
        ran("loginctl", &["enable-linger", USER])?;
        say(format_args!("made {USER} linger"));
    }
    Ok(())
}

fn ensure_engine_scratch(uid: u32, gid: u32) -> Result<(), String> {
    let Some(engine) = crate::job::EngineMount::detect()? else {
        return Ok(());
    };
    let scratch = engine.scratch();
    fs::create_dir_all(&scratch).context(scratch.display())?;
    let meta = fs::metadata(&scratch).context(scratch.display())?;
    if meta.uid() != uid || meta.gid() != gid {
        chown(&scratch, Some(uid), Some(gid)).context(scratch.display())?;
        say(format_args!("gave {} to {USER}", scratch.display()));
    }
    if meta.permissions().mode() & 0o7777 != 0o700 {
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700))
            .context(scratch.display())?;
        say(format_args!("made {} 0700", scratch.display()));
    }
    Ok(())
}

fn getent(database: &str, key: &str) -> Result<Option<String>, String> {
    match run(command("getent", &[database, key])) {
        Ok(output) => stdx::process::printed(output).map(Some),
        // getent(1) exits 2 when absent.
        Err(Failure::Exited { output, .. }) if output.status.code() == Some(2) => Ok(None),
        Err(failure) => Err(failure.to_string()),
    }
}

fn units(units: &[&str], changed: bool, enabled: &[&str], started: &[&str]) -> Result<(), String> {
    if changed || unloaded(units)? {
        systemctl(&["daemon-reload"])?;
    }
    let mut disabled = Vec::new();
    // `is-enabled` exits 0 if any listed unit is enabled, so check one by one.
    for &unit in enabled {
        match run(command("systemctl", &["is-enabled", "--quiet", unit])) {
            Ok(_) => {}
            Err(Failure::Exited { .. }) => disabled.push(unit),
            Err(failure) => return Err(failure.to_string()),
        }
    }
    if !disabled.is_empty() {
        systemctl(&[&["enable"], &disabled[..]].concat())?;
        say(format_args!("enabled {}", disabled.join(" ")));
    }
    systemctl(&[&["start"], started].concat())
}

fn unloaded(units: &[&str]) -> Result<bool, String> {
    let mut args = vec!["show", "--property=NeedDaemonReload"];
    args.extend(units);
    let output = run(command("systemctl", &args)).map_err(|failure| failure.to_string())?;
    let shown = String::from_utf8_lossy(&output.stdout);
    Ok(shown.lines().any(|line| line == "NeedDaemonReload=yes"))
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    ran("systemctl", args)
}

fn ran(program: &str, args: &[&str]) -> Result<(), String> {
    run(command(program, args))
        .map(drop)
        .map_err(|failure| failure.to_string())
}

fn command(program: &str, args: &[&str]) -> Command {
    let mut command = stdx::process::command(program, Environment::Only(&["PATH"]));
    command.args(args);
    command
}

fn run(mut command: Command) -> Result<std::process::Output, Failure> {
    stdx::process::run(
        &mut command,
        Run::new(Bound::Within(SYSTEM_TIMEOUT), Echo::Silent),
    )
}
