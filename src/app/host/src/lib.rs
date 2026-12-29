mod pin;
pub mod settings;

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use controller_protocol::link::USER;
use jobs::UNIT_PREFIX;
pub use pin::ReleasePin;
use process::{Bound, Environment, Failure, Run};
use stdx::Context as _;
use voice::say;

pub const ADMIN: &str = "/usr/local/sbin/pumpkin-admin";

const SYSTEM_TIMEOUT: Duration = Duration::from_mins(2);

const UPTIME: &str = "/proc/uptime";

pub fn searchable(dir: &Path) -> Result<(), String> {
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

pub fn mark(mark: &Path) -> Result<File, String> {
    let made = File::options().create(true).append(true).open(mark);
    let made = made.context(mark.display())?;
    made.set_modified(SystemTime::now())
        .context(mark.display())?;
    Ok(made)
}

pub struct UserPasswd {
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shell: String,
}

pub fn user_passwd() -> Result<Option<UserPasswd>, String> {
    let Some(entry) = getent("passwd", USER)? else {
        return Ok(None);
    };
    let fields: Vec<&str> = entry.trim_end().split(':').collect();
    let parsed = match fields[..] {
        [_, _, uid, gid, _, home, shell] => (uid.parse::<u32>().ok())
            .zip(gid.parse::<u32>().ok())
            .map(|(uid, gid)| UserPasswd {
                uid,
                gid,
                home: PathBuf::from(home),
                shell: shell.to_owned(),
            }),
        _ => None,
    };
    let Some(passwd) = parsed else {
        return Err(format!(
            "`getent passwd {USER}` gives `{}`: expected an entry of passwd(5), 7 fields with a \
             numeric UID and GID",
            entry.trim_end().escape_debug()
        ));
    };
    Ok(Some(passwd))
}

pub fn user_group_exists() -> Result<bool, String> {
    Ok(getent("group", USER)?.is_some())
}

fn getent(database: &str, key: &str) -> Result<Option<String>, String> {
    match run(command("getent", &[database, key])) {
        Ok(output) => process::printed(output).map(Some),
        Err(Failure::Exited { output, .. }) if output.status.code() == Some(2) => Ok(None),
        Err(failure) => Err(failure.to_string()),
    }
}

pub fn job_units(passwd: &UserPasswd) -> Result<String, String> {
    let runtime_dir = jobs::runtime_dir_for(passwd.uid);
    let socket = runtime_dir.join("systemd/private");
    if !socket.try_exists().context(socket.display())? {
        return Ok(String::new());
    }
    let pattern = format!("{UNIT_PREFIX}*");
    let args = [
        "--user",
        "list-units",
        "--type=service",
        "--state=active,activating,deactivating",
        "--no-legend",
        "--plain",
        &pattern,
    ];
    let mut command = command("systemctl", &args);
    command.uid(passwd.uid).gid(passwd.gid);
    #[expect(
        clippy::disallowed_methods,
        reason = "`systemctl --user` finds the user's manager by it alone"
    )]
    command.env("XDG_RUNTIME_DIR", &runtime_dir);
    let listed = run(command).map_err(|failure| failure.to_string())?;
    process::printed(listed)
}

pub fn failed_units() -> Result<Vec<String>, String> {
    let args = [
        "list-units",
        "--state=failed",
        "--no-legend",
        "--plain",
        "pumpkin-*",
    ];
    let listed = run(command("systemctl", &args)).map_err(|failure| failure.to_string())?;
    let listed = process::printed(listed)?;
    let units = listed
        .lines()
        .filter_map(|line| line.split_whitespace().next());
    Ok(units.map(str::to_owned).collect())
}

pub fn ran(program: &str, args: &[&str]) -> Result<(), String> {
    run(command(program, args))
        .map(drop)
        .map_err(|failure| failure.to_string())
}

pub fn command(program: &str, args: &[&str]) -> Command {
    let mut command = process::command(program, Environment::Only(&["PATH"]));
    command.args(args);
    command
}

pub fn run(mut command: Command) -> Result<Output, Failure> {
    process::run(&mut command, Run::new(Bound::Within(SYSTEM_TIMEOUT)))
}

pub fn up_seconds() -> Result<u64, String> {
    let uptime = fs::read_to_string(UPTIME).context(UPTIME)?;
    let seconds = uptime.split(['.', ' ']).next().unwrap_or_default();
    seconds.parse().map_err(|_| {
        format!(
            "{UPTIME} holds `{}`: expected the seconds since the machine booted, first, as \
             Linux writes them",
            uptime.trim().escape_debug()
        )
    })
}
