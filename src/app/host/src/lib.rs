mod pin;
pub mod settings;
mod source;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use controller_protocol::link::USER;
pub use pin::{ReleasePin, valid_tag};
pub use source::{Source, parameter_value};
use stdx::Context as _;
use stdx::process::{Bound, Echo, Environment, Failure, Run};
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
        Ok(output) => stdx::process::printed(output).map(Some),
        Err(Failure::Exited { output, .. }) if output.status.code() == Some(2) => Ok(None),
        Err(failure) => Err(failure.to_string()),
    }
}

pub fn ran(program: &str, args: &[&str]) -> Result<(), String> {
    run(command(program, args))
        .map(drop)
        .map_err(|failure| failure.to_string())
}

pub fn command(program: &str, args: &[&str]) -> Command {
    let mut command = stdx::process::command(program, Environment::Only(&["PATH"]));
    command.args(args);
    command
}

pub fn run(mut command: Command) -> Result<Output, Failure> {
    stdx::process::run(
        &mut command,
        Run::new(Bound::Within(SYSTEM_TIMEOUT), Echo::Silent),
    )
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
