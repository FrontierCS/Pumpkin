mod commands;
mod copy;
mod follow;
mod hashed;
mod link;
mod linking;
mod listing;
mod location;
mod said;
mod send;
mod viewing;

use std::fs::{self, DirBuilder, File, TryLockError};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{env, fmt};

use aws_host::client;
pub use commands::{cancel, reap, run, wait};
use config::controller::{Address, Name};
use config::{Find, Interface};
use controller_protocol::link::USER;
pub use listing::ls;
use location::{Found, Located, Location};
use stdx::Context as _;
use stdx::process::{self, Echo, Environment, Run};
pub use viewing::Viewing;
use voice::{next, say};
use workspace::Workspace;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SHORT_TIMEOUT: Duration = Duration::from_mins(10);

// Eight openings, after Ansible's backoff for a connection that did not get through.
// https://github.com/ansible/ansible/blob/2a4acd774aec2625b09cca2284cb2a08654e4cdd/lib/ansible/plugins/connection/ssh.py#L550-L610
const OPENINGS: u32 = 8;

// Each controller's copies are kept apart, as git keeps each remote's branches in
// `refs/remotes/<name>/`:
// https://github.com/git/git/blob/f7de81456940dd6f3274e461149bba12965de609/Documentation/glossary-content.adoc#L615-L622
pub fn copies(name: &Name) -> Result<PathBuf, String> {
    Ok(PathBuf::from(Workspace::find()?.runs_utf8()?).join(name))
}

pub fn at(client: &config::Client) -> next::At {
    named(&client.controller.name, client.config.as_deref())
}

fn named(name: &Name, config: Option<&str>) -> next::At {
    next::At::Controller {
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

fn locked(path: &Path, waiting: fmt::Arguments<'_>) -> Result<File, String> {
    held(private(path)?, path, waiting)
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

fn private(path: &Path) -> Result<File, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path);
    file.context(path.display())
}

// A credential, so beside the configuration, outside every workspace; one for the machine, so
// that a controller's admin lists it once, whatever workspace reaches it.
fn kept() -> Result<PathBuf, String> {
    let home = env::var_os("HOME").filter(|home| !home.is_empty()).ok_or(
        "HOME is unset or empty: set it, as this machine's key to its controllers is below it",
    )?;
    let config = Path::new(&home).join(".config/pumpkin");
    let kept = config.join("ssh");
    if kept.join("key.pub").exists() {
        return Ok(kept);
    }
    let made = DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&config);
    made.context(config.display())?;
    // Made apart and moved in whole, so that of the commands that start at once on a new machine,
    // the first to move its key in is the one all of them use; the others' go.
    let mut made = tempfile::Builder::new();
    let made = made
        .prefix(".ssh-")
        .permissions(fs::Permissions::from_mode(0o700));
    let made = made.tempdir_in(&config);
    let made = made.context(config.display())?;
    let mut keygen = process::command("ssh-keygen", Environment::Only(&["PATH"]));
    keygen.args(["-q", "-t", "ed25519", "-N", "", "-C", "pumpkin", "-f"]);
    keygen.arg(made.path().join("key"));
    let how = Run::new(process::Bound::Within(SHORT_TIMEOUT), Echo::Silent);
    process::run(&mut keygen, how).map_err(|failure| failure.to_string())?;
    if let Err(error) = fs::rename(made.path(), &kept)
        && !kept.join("key.pub").exists()
    {
        return Err(error).context(kept.display());
    }
    Ok(kept)
}

pub(crate) struct Reached {
    find: Find,
    name: Name,
    config: Option<String>,
    alias: String,
    kept: PathBuf,
    location: Location,
    linked: Option<(linking::Linked, Found)>,
}

impl Reached {
    pub(crate) fn reach(client: &config::Client) -> Result<Self, String> {
        let config::Controller { name, find } = &client.controller;
        let alias = match find {
            Find::Ec2 {
                region,
                interface: Interface::PrivateIp,
                ..
            } => format!("{name}.{}", region.as_str()),
            Find::Ec2 {
                region,
                interface: Interface::PublicIp,
                ..
            } => format!("{name}.{}.public_ip", region.as_str()),
            Find::Address(address) => format!("[{}]:{}", address.host(), address.port()),
        };
        let location = Location::new(Workspace::find()?.controller().join(&alias))?;
        let kept = kept()?;
        Ok(Self {
            find: find.clone(),
            name: name.clone(),
            config: client.config.clone(),
            alias,
            kept,
            location,
            linked: None,
        })
    }

    fn at(&self) -> next::At {
        named(&self.name, self.config.as_deref())
    }

    fn found(&self) -> Result<Found, String> {
        self.location.recent()?;
        match self.location.found()? {
            Some(found) => Ok(found),
            None => self.location.repair(&self.name, None, || self.locate()),
        }
    }

    fn locate(&self) -> Result<Located, String> {
        match &self.find {
            Find::Ec2 {
                region, interface, ..
            } => client::find(region, &self.name, *interface)
                .map(|client::Found { instance, address }| Located::Ec2 { instance, address }),
            Find::Address(address) => Ok(Located::Address(address.clone())),
        }
    }

    fn host_refused(&self, said: &str) -> String {
        let hosts = self.kept.join("known_hosts");
        format!(
            "{said}: verify the host key for controller `{}` with its administrator. If its key changed as expected, unpin the old key: ssh-keygen -R {} -f {}",
            self.name,
            next::quoted(&self.alias),
            next::quoted(&hosts.to_string_lossy())
        )
    }

    fn key_refused(&self) -> Result<String, String> {
        let public = self.kept.join("key.pub");
        let line = fs::read_to_string(&public).context(public.display())?;
        let list = match self.find {
            Find::Ec2 { .. } => "in deploy/aws's `members`, and to apply",
            Find::Address(_) => "to the controller's members' list",
        };
        Ok(format!(
            "controller `{}` refused this machine's key: ask its admin to add this line under \
             your name {list}: \"{}\". If the key is listed already, run the command again in a \
             minute, once the controller has copied the list",
            self.name,
            line.trim_end()
        ))
    }

    fn repair(&self, previous: &Found, said: &str) -> Result<Found, String> {
        self.location.repair(&self.name, Some(previous), || match (&self.find, &previous.at) {
            (Find::Ec2 { interface, .. }, Located::Ec2 { address, .. }) => {
                let probe = client::answers(*address);
                self.locate().map_err(|error| match probe {
                    Ok(()) => format!("{said}; finding the controller again: {error}"),
                    Err(probe) => format!("{said}; SSH at its last {}: {probe}: {}; finding the controller again: {error}", interface.address(), client::unanswered(&probe, *interface)),
                })
            }
            (Find::Address(_), _) | (Find::Ec2 { .. }, Located::Address(_)) => self.locate(),
        })
    }

    fn ssh_command() -> Command {
        stdx::process::command("ssh", Environment::Only(&["HOME", "PATH"]))
    }

    fn remote(&self, ssh: &mut Command, at: &Located, remote: &str) {
        ssh.args(self.ssh_options());
        let host = match at {
            Located::Ec2 { address, .. } => address.to_string(),
            Located::Address(address) => {
                ssh.args(["-o".to_owned(), format!("Port={}", address.port())]);
                address.host().to_owned()
            }
        };
        ssh.arg(format!("{USER}@{host}")).arg(remote);
    }

    fn ssh_options(&self) -> Vec<String> {
        let mut words = vec!["-F".to_owned(), "/dev/null".to_owned(), "-i".to_owned()];
        words.push(self.kept.join("key").display().to_string());
        let known_hosts = self.kept.join("known_hosts").display().to_string();
        words.extend([
            "-o".to_owned(),
            format!("UserKnownHostsFile={known_hosts}"),
            "-o".to_owned(),
            format!("HostKeyAlias={}", self.alias),
        ]);
        let options = [
            "IdentitiesOnly=yes",
            "BatchMode=yes",
            "StrictHostKeyChecking=accept-new",
            "LogLevel=ERROR",
            "Compression=no",
            "ServerAliveInterval=30",
        ];
        for option in options {
            words.extend(["-o".to_owned(), option.to_owned()]);
        }
        words.extend([
            "-o".to_owned(),
            format!("ConnectTimeout={}", CONNECT_TIMEOUT.as_secs()),
        ]);
        words
    }
}
