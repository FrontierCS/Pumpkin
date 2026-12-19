mod active;
mod file;
mod gateway_ports;
mod idle;
mod members;
mod release;

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown};
use std::path::Path;
use std::{fs, io};

pub use active::active;
use controller_protocol::link::USER;
pub use file::{Kind, Target};
pub(crate) use file::{target, target_if_present};
use gateway_ports::GATEWAY_PORTS;
use host::{ADMIN, UserPasswd, command, ran, run, user_passwd};
pub use idle::idle;
pub use members::members;
pub use release::release;
use stdx::process::Failure;
use stdx::{Context as _, whole};
use voice::{Exit, say};

const SHELL: &str = "/bin/sh";

const UID: u32 = 1001;

const UNITS_DIR: &str = "/etc/systemd/system";

const IDLE_TIMER: &str = "pumpkin-idle.timer";

const MEMBERS_TIMER: &str = "pumpkin-members.timer";

const RELEASE_TIMER: &str = "pumpkin-release.timer";

const UNITS: [(&str, &str); 2] = [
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

const RELEASE_UNITS: [(&str, &str); 2] = [
    (
        "pumpkin-release.service",
        include_str!("host/pumpkin-release.service"),
    ),
    (RELEASE_TIMER, include_str!("host/pumpkin-release.timer")),
];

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

pub fn install(target: &Target) -> Result<Exit, String> {
    if !rustix::process::geteuid().is_root() {
        return Err(
            "this `pumpkin-admin install` doesn't run as root: run it as root, as with sudo"
                .to_owned(),
        );
    }
    if target.checks_gateway_ports() {
        ports()?;
    }
    members::copy(target)?;
    file::write(target)?;
    user()?;
    let exe = workspace::exe("expected the `pumpkin-admin` to install")?;
    if !release::try_install_links(&exe)? {
        let bytes = fs::read(&exe).context(exe.display())?;
        wrote(Path::new(ADMIN), &bytes, 0o755)?;
    }
    install_units(target)?;
    install_sshd()?;
    release::mark_converged(&exe)?;
    Ok(Exit::Success)
}

fn install_units(target: &Target) -> Result<(), String> {
    let mut units = UNITS.to_vec();
    let mut timers = vec![MEMBERS_TIMER];
    if target.idles() {
        units.extend_from_slice(&IDLE_UNITS);
        timers.push(IDLE_TIMER);
    }
    if target.syncs_release() {
        units.extend_from_slice(&RELEASE_UNITS);
        timers.push(RELEASE_TIMER);
    }
    let unit = "pumpkin-boot.service";
    let path = Path::new(UNITS_DIR).join(unit);
    let mut changed = path.try_exists().context(path.display())?;
    if changed {
        systemctl(&["disable", "--no-reload", unit])?;
        fs::remove_file(&path).context(path.display())?;
    }
    for &(file, text) in &units {
        changed |= wrote(
            &Path::new(UNITS_DIR).join(file),
            fill(text).as_bytes(),
            0o644,
        )?;
    }
    let names: Vec<&str> = units.iter().map(|&(unit, _)| unit).collect();
    self::units(&names, changed, &timers)
}

fn install_sshd() -> Result<(), String> {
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
        return Ok(());
    }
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
    Ok(())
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

fn user() -> Result<(), String> {
    let added = user_passwd()?.is_none();
    if added {
        let uid = format!("--uid={UID}");
        let shell = format!("--shell={SHELL}");
        let group_arg = if host::user_group_exists()? {
            format!("--gid={USER}")
        } else {
            "--user-group".to_owned()
        };
        let args = ["--create-home", group_arg.as_str(), &uid, &shell, USER];
        ran("useradd", &args)?;
        say(format_args!("added the user {USER}"));
    }
    let Some(UserPasswd {
        uid,
        gid,
        home,
        shell,
    }) = user_passwd()?
    else {
        return Err(format!(
            "`getent passwd {USER}` found no entry after useradd"
        ));
    };
    if !added && shell != SHELL {
        ran("usermod", &[&format!("--shell={SHELL}"), USER])?;
        say(format_args!("made {SHELL} the shell of {USER}"));
    }
    if fs::metadata(&home).context(home.display())?.uid() != uid {
        chown(&home, Some(uid), Some(gid)).context(home.display())?;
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

fn units(units: &[&str], changed: bool, timers: &[&str]) -> Result<(), String> {
    if changed || unloaded(units)? {
        systemctl(&["daemon-reload"])?;
    }
    let mut disabled = Vec::new();
    for &unit in timers {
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
    systemctl(&[&["start"], timers].concat())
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
