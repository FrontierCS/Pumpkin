use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::time::Duration;

use controller_protocol::link::USER;
use stdx::Context as _;
use voice::Exit;

use crate::machine::{self, command, mark, ran, run, user_passwd};
use crate::serve::WORKED;

const IDLE: Duration = Duration::from_mins(30);

const DIR: &str = "/var/lib/pumpkin";

const BUSY: &str = "/var/lib/pumpkin/busy";

pub fn idle() -> Result<Exit, String> {
    if login()? || jobs()? {
        fs::create_dir_all(DIR).context(DIR)?;
        mark(Path::new(BUSY))?;
        return Ok(Exit::Success);
    }
    let worked = match user_passwd()? {
        Some(user) => {
            let worked = user.home.join(WORKED);
            // The lock first, as a request renews the time before it lets go.
            locked(&worked)? || lately(&worked)?
        }
        None => false,
    };
    if !worked && !lately(Path::new(BUSY))? && machine::up_seconds()? >= IDLE.as_secs() {
        ran("systemctl", &["poweroff"])?;
    }
    Ok(Exit::Success)
}

fn locked(mark: &Path) -> Result<bool, String> {
    let file = match File::open(mark) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context(mark.display()),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error).context(mark.display()),
    }
}

fn lately(mark: &Path) -> Result<bool, String> {
    match fs::metadata(mark).and_then(|mark| mark.modified()) {
        Ok(marked) => Ok(!matches!(marked.elapsed(), Ok(since) if since >= IDLE)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context(mark.display()),
    }
}

fn jobs() -> Result<bool, String> {
    let Some(passwd) = user_passwd()? else {
        return Ok(false);
    };
    Ok(!machine::job_units(&passwd)?.trim().is_empty())
}

/// A member's login doesn't count, as a script may repeat an `ls` all day.
fn login() -> Result<bool, String> {
    let listed = run(command("loginctl", &["list-sessions", "--no-legend"]));
    let listed = process::printed(listed.map_err(|failure| failure.to_string())?)?;
    let mut users = listed
        .lines()
        .filter_map(|line| line.split_whitespace().nth(2));
    Ok(users.any(|user| user != USER))
}
