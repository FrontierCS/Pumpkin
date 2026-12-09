//! Finding a controller's EC2 instance by its tag, starting it, and waiting until its `sshd`
//! answers at the address that the configuration's `ssh_interface` names.

use std::fs::{self, DirBuilder};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, io, thread};

use aws::ec2::{Filter, Instance, InstanceState};
use aws::iam::Call;
use aws::{Bound, Client, Region};
use jiff::Timestamp;
use stdx::process::{self, Echo, Environment, Run};
use stdx::{Context as _, Deadline};

use super::{Located, Name, SHORT_TIMEOUT};
use crate::config::Interface;
use crate::iam::CLIENT;
use crate::say;

// The tag that `deploy/aws` puts on the controller's instance, valued with the controller's name.
const TAG: &str = "pumpkin:controller";

// How long a controller has, from its launch, to run and have its `sshd` answer. An instance that
// EC2 starts does both within a few minutes; past this, something else is wrong.
const START_TIMEOUT: Duration = Duration::from_mins(10);

const START_POLL: Duration = Duration::from_secs(5);

// How long a probe of `sshd` waits to connect. A connection takes milliseconds inside the
// controller's VPC, and under a tenth of a second from another region of the same continent to its
// public address, so a longer wait would only delay the next probe. SkyPilot's:
// https://github.com/skypilot-org/skypilot/blob/052914aaccb29a9a2364dd73654f2e61f0af42a0/sky/provision/provisioner.py#L500-L501
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// The directory that holds this machine's `ssh` key to its controllers, `key` and `key.pub`,
/// which this makes if there is none, and `known_hosts`, which pins the host key that each
/// controller showed first, by its [`Reached::alias`](super::Reached::alias). Processes may call
/// it at once.
// A credential, so beside the configuration, outside every workspace; one for the machine, so
// that a controller's admin lists it once, whatever workspace reaches it.
pub(super) fn kept() -> Result<PathBuf, String> {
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

/// Finds controller `name` in `region` by its tag, starts it if it is stopped, and waits until its
/// `sshd` answers at its address that `interface` names, and returns where it is.
pub(super) fn find(region: &Region, name: &Name, interface: Interface) -> Result<Located, String> {
    let client = Client::connect(region.clone())?;
    let found = describe_tagged(&client, &CLIENT.describe, name)?;
    let mut instances = found
        .into_iter()
        .filter(|instance| instance.state.is_live());
    let (Some(instance), None) = (instances.next(), instances.next()) else {
        return Err(format!(
            "no one instance in {} carries the tag {TAG}={name}: name the controller that \
             `deploy/aws` made, with the `name` and the region it was applied with",
            region.as_str()
        ));
    };
    ready(&client, name, &instance.instance_id, interface)
}

/// The tag of controller `name`'s instance, as `key=value`.
pub(crate) fn tag(name: &Name) -> String {
    format!("{TAG}={name}")
}

/// The EC2 instances matching controller `name`'s tag (including terminated ones), read via `call`.
pub(crate) fn tagged_instances(
    client: &Client,
    call: &'static Call,
    name: &Name,
) -> Result<Vec<Instance>, String> {
    describe_tagged(client, call, name)
}

fn describe_tagged(
    client: &Client,
    call: &'static Call,
    name: &Name,
) -> Result<Vec<Instance>, String> {
    let tag_filter = format!("tag:{TAG}");
    let value = name.to_string();
    let values = [value.as_str()];
    let filters = [Filter {
        name: &tag_filter,
        values: &values,
    }];
    client
        .ec2_describe_instances(call, &filters, Bound::Call)
        .map_err(|error| error.to_string())
}

fn ready(client: &Client, name: &Name, id: &str, interface: Interface) -> Result<Located, String> {
    let by = Deadline::after(START_TIMEOUT);
    let mut started = None;
    loop {
        let instance = instance(client, name, id)?;
        match instance.state {
            InstanceState::Running => return answering(name, instance, interface, started),
            InstanceState::Stopped if started.is_none() => {
                say(format_args!(
                    "starting controller `{name}`, {id}, which is stopped"
                ));
                start(client, id)?;
                started = Some(Instant::now());
                continue;
            }
            // On its way to running, or to being stopped, which a start then follows.
            InstanceState::Pending | InstanceState::Stopping | InstanceState::Stopped => {}
            state @ (InstanceState::ShuttingDown | InstanceState::Terminated) => {
                return Err(format!(
                    "controller `{name}`, {id}, is {state}: start it again once it can be"
                ));
            }
        }
        if by.remaining().is_none() {
            return Err(format!(
                "controller `{name}`, {id}, is {} after {} s: expected it to run by then",
                instance.state,
                START_TIMEOUT.as_secs()
            ));
        }
        thread::sleep(START_POLL);
    }
}

/// The state that EC2 gives instance `id` of controller `name`, and the instance's address that
/// `interface` names, if it has one now.
pub(super) fn state(
    client: &Client,
    name: &Name,
    id: &str,
    interface: Interface,
) -> Result<(InstanceState, Option<IpAddr>), String> {
    let instance = instance(client, name, id)?;
    let address = address(&instance, interface);
    Ok((instance.state, address))
}

/// Starts instance `id`, as `ec2:StartInstances` does: one that runs or is starting is left so.
pub(super) fn start(client: &Client, id: &str) -> Result<(), String> {
    client
        .ec2_start_instances(&CLIENT.start, &[id], Bound::Call)
        .map_err(|error| error.to_string())
}

fn address(instance: &Instance, interface: Interface) -> Option<IpAddr> {
    match interface {
        Interface::PrivateIp => instance.private_ip_address.map(IpAddr::V4),
        Interface::PublicIp => instance.public_ip_address.map(IpAddr::V4),
    }
}

fn instance(client: &Client, name: &Name, id: &str) -> Result<Instance, String> {
    let values = [id];
    let filters = [Filter {
        name: "instance-id",
        values: &values,
    }];
    let found = client
        .ec2_describe_instances(&CLIENT.describe, &filters, Bound::Call)
        .map_err(|error| error.to_string())?;
    found.into_iter().next().ok_or_else(|| {
        format!("controller `{name}`, {id}, is no longer there: run the command again")
    })
}

/// Waits until the `sshd` of `instance`, which runs, answers at its address that `interface`
/// names, until `START_TIMEOUT` after its launch, and says how long that took if this command
/// `started` it.
fn answering(
    name: &Name,
    instance: Instance,
    interface: Interface,
    started: Option<Instant>,
) -> Result<Located, String> {
    let address = address(&instance, interface);
    let Instance {
        instance_id: id,
        launch_time,
        ..
    } = instance;
    let Some(address) = address else {
        return Err(unaddressed(name, &id, interface));
    };
    let launch_time = launch_time.ok_or_else(|| {
        format!("`ec2:DescribeInstances` returned no launch time for instance `{id}`")
    })?;
    let launched: Timestamp = launch_time.parse().map_err(|error| {
        format!(
            "the launch time that `ec2:DescribeInstances` returned, `{launch_time}`, isn't a \
             time: {error}"
        )
    })?;
    let launched = Duration::try_from(launched.as_duration()).unwrap_or_default();
    let by = Deadline::at_unix(launched.saturating_add(START_TIMEOUT));
    let waiting = Instant::now();
    loop {
        let Err(error) = answers(address) else {
            if let Some(started) = started {
                say(format_args!(
                    "controller `{name}` answers, after {} s",
                    started.elapsed().as_secs()
                ));
            }
            return Ok(Located::Ec2 {
                instance: id,
                address,
            });
        };
        if by.remaining().is_none() {
            return Err(format!(
                "controller `{name}`, {id}, didn't answer SSH at its {}, {address}, in the {} s \
                 it was waited for: {error}: {}",
                interface.address(),
                waiting.elapsed().as_secs(),
                unanswered(&error, interface)
            ));
        }
        thread::sleep(START_POLL);
    }
}

/// Why controller `name`, instance `id`, which runs with no address that `interface` names, can't
/// be reached, and what was expected.
pub(super) fn unaddressed(name: &Name, id: &str, interface: Interface) -> String {
    let expected = match interface {
        Interface::PrivateIp => "the one of its subnet that `deploy/aws` gives it",
        Interface::PublicIp => "the one that EC2 gives it at each start, as `deploy/aws` asks",
    };
    format!(
        "controller `{name}`, {id}, runs with no {}: expected {expected}",
        interface.address()
    )
}

/// Why `sshd` of a controller that runs didn't answer a probe ([`answers`]) at its address that
/// `interface` names, which failed with `error`, and what to do.
pub(super) fn unanswered(error: &io::Error, interface: Interface) -> &'static str {
    match (error.kind(), interface) {
        // A security group drops what it doesn't admit, so a refusal is the instance's.
        (io::ErrorKind::ConnectionRefused, _) => {
            "nothing listens there, as when the controller is stopping though EC2 says it runs, \
             or its `sshd` is down: run the command again shortly"
        }
        (
            io::ErrorKind::TimedOut
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable,
            Interface::PrivateIp,
        ) => {
            "this machine doesn't reach the controller from an address of the controller's VPC: \
             run the command from a machine in that VPC, or through a VPN that translates its \
             addresses into the VPC's"
        }
        (
            io::ErrorKind::TimedOut
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable,
            Interface::PublicIp,
        ) => {
            "this machine doesn't reach the controller from an address that deploy/aws's \
             `ssh_from` lists: ask its admin to list this machine's public IPv4 address there, \
             and to apply"
        }
        _ => "run the command again",
    }
}

/// Whether a connection to `sshd`'s port at `address` opens within `PROBE_TIMEOUT`, or why not.
// A connection alone: a booting controller's `sshd` takes one before it admits logins, and one
// past `MaxStartups` sends no banner, "Not allowed at this time" in its place, so a login still has
// to be tried, as SkyPilot tries one after its probe:
// https://github.com/skypilot-org/skypilot/blob/052914aaccb29a9a2364dd73654f2e61f0af42a0/sky/provision/provisioner.py#L478-L515
// https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/sshd.c#L589-L639
pub(super) fn answers(address: IpAddr) -> io::Result<()> {
    // The port of `sshd`, which `deploy/aws` admits.
    TcpStream::connect_timeout(&SocketAddr::new(address, 22), PROBE_TIMEOUT).map(drop)
}
