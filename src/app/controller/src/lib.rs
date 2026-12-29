mod commands;
mod copy;
mod follow;
mod hashed;
mod link;
mod linking;
mod listing;
mod said;
mod send;
mod viewing;

use std::fmt;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub use commands::{Found, cancel, found, reap, run, wait};
use config::controller::{Address, Name};
pub use listing::ls;
use process::{Bound, Environment, Failure, Run};
use rustix::process::Signal;
use schema::ir::Argv;
use stdx::{Context as _, signal};
pub use viewing::view;
use voice::{next, say};
use workspace::Workspace;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SHORT_TIMEOUT: Duration = Duration::from_mins(10);

const START_TIMEOUT: Duration = Duration::from_mins(1);

// Each controller's copies are kept apart, as git keeps each remote's branches in
// `refs/remotes/<name>/`:
// https://github.com/git/git/blob/f7de81456940dd6f3274e461149bba12965de609/Documentation/glossary-content.adoc#L615-L622
fn copies(name: &Name) -> Result<PathBuf, String> {
    Ok(PathBuf::from(Workspace::find()?.runs_utf8()?).join(name))
}

fn at(client: &config::Client) -> next::At {
    named(&client.controller.name, client.config.as_deref())
}

fn named(name: &Name, config: Option<&str>) -> next::At {
    next::At::Controller {
        program: next::program(),
        config: config.map(str::to_owned),
        name: name.to_string(),
    }
}

fn when(pause: Duration) -> String {
    match pause.as_secs() {
        0 => "now".to_owned(),
        seconds => format!("in {seconds} s"),
    }
}

fn held(file: File, path: &Path, waiting: fmt::Arguments<'_>) -> Result<File, String> {
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(TryLockError::WouldBlock) => {}
        Err(TryLockError::Error(error)) => return Err(error).context(path.display()),
    }
    say(waiting);
    file.lock().context(path.display())?;
    Ok(file)
}

fn start(start: &Argv) -> Result<String, Failure> {
    let environment = Environment::Inherited("a cloud's CLI reads variables of its own");
    let mut command = process::command(start.program(), environment);
    let how = Run::new(Bound::Within(START_TIMEOUT)).named("start");
    let signals = signal::catch_scoped(&[Signal::INT, Signal::TERM, Signal::HUP]);
    let ran = process::run(command.args(start.args()), how.interruptible());
    let caught = signal::caught();
    drop(signals);
    if let Some(caught) = caught {
        let _ = rustix::process::kill_process(rustix::process::getpid(), caught);
    }
    ran.map(|output| String::from_utf8_lossy(&output.stderr).trim().to_owned())
}

struct Reached {
    name: Name,
    address: Address,
    start: Option<Argv>,
    config: Option<String>,
    held: linking::Held,
}

impl Reached {
    fn reach(client: &config::Client) -> Self {
        let config::Controller {
            name,
            address,
            start,
            ..
        } = &client.controller;
        Self {
            name: name.clone(),
            address: address.clone(),
            start: start.clone(),
            config: client.config.clone(),
            held: linking::Held::Unopened,
        }
    }

    fn at(&self) -> next::At {
        named(&self.name, self.config.as_deref())
    }

    fn host_refused(&self, said: &str) -> String {
        format!(
            "{said}: compare its host key with the one that the controller's admin gives. If `ssh` \
             says above that the key has changed, run the `ssh-keygen` command that it gives. Then \
             accept the key: ssh {} true",
            self.address
        )
    }

    fn key_refused(&self, said: &str) -> String {
        format!(
            "controller `{}` refused this machine's SSH key: {said}: give its admin the public key \
             that `ssh` uses here, such as `~/.ssh/id_ed25519.pub`, for the members' list. If it is \
             listed already, see that this asks for nothing: ssh {} true. A controller that has just \
             been set up or replaced may take some minutes to copy the list",
            self.name, self.address
        )
    }

    fn keys_refused(&self, said: &str) -> String {
        format!(
            "controller `{}` refused this machine's SSH keys: {said}: name the one that is on the \
             members' list as `IdentityFile`, with `IdentitiesOnly yes`, for its host in your `ssh` \
             configuration",
            self.name
        )
    }

    fn ssh(&self, flags: &[&str], remote: &str) -> Command {
        let mut ssh = process::command(
            "ssh",
            Environment::Inherited(
                "`ssh` and what its configuration runs read variables of their own",
            ),
        );
        // No question, as nobody may be there to answer when a link is opened again.
        let options = [
            "BatchMode=yes",
            "LogLevel=ERROR",
            "RemoteCommand=none",
            "ServerAliveInterval=30",
        ];
        for option in options {
            ssh.args(["-o", option]);
        }
        ssh.arg("-o")
            .arg(format!("ConnectTimeout={}", CONNECT_TIMEOUT.as_secs()));
        ssh.args(flags).arg(self.address.to_string()).arg(remote);
        ssh
    }
}
