use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use std::{io, thread};

use aws::ec2::{InstanceState, State};
use aws::{Bound, Cli, Region};
use config::Interface;
use config::controller::Name;
use jiff::Timestamp;
use serde::Deserialize;
use stdx::Deadline;
use voice::say;

use crate::controller_instances::{instances, live, tag, tagged};
use crate::iam::CLIENT;

// How long a controller has, from its launch, to run and have its `sshd` answer. An instance that
// EC2 starts does both within a few minutes; past this, something else is wrong.
const START_TIMEOUT: Duration = Duration::from_mins(10);

const START_POLL: Duration = Duration::from_secs(5);

// How long a probe of `sshd` waits to connect. A connection takes milliseconds inside the
// controller's VPC, and under a tenth of a second from another region of the same continent to its
// public address, so a longer wait would only delay the next probe. SkyPilot's:
// https://github.com/skypilot-org/skypilot/blob/052914aaccb29a9a2364dd73654f2e61f0af42a0/sky/provision/provisioner.py#L500-L501
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Instance {
    #[serde(rename = "InstanceId")]
    id: String,
    state: InstanceState,
    launch_time: String,
    private_ip_address: Option<IpAddr>,
    public_ip_address: Option<IpAddr>,
}

pub struct Found {
    pub instance: String,
    pub address: IpAddr,
}

pub fn find(region: &Region, name: &Name, interface: Interface) -> Result<Found, String> {
    let cli = Cli::connect(region.clone())?;
    let live = |instance: &Instance| live(instance.state.name);
    let found: Vec<Instance> = instances(&cli, &CLIENT.describe, &tagged(name.as_str()))?;
    let mut instances = found.into_iter().filter(live);
    let (Some(instance), None) = (instances.next(), instances.next()) else {
        return Err(format!(
            "no one instance in {} carries the tag {}: name the controller that `deploy/aws` \
             made, with the `name` and the region it was applied with",
            region.as_str(),
            tag(name.as_str())
        ));
    };
    ready(&cli, name, &instance.id, interface)
}

fn ready(cli: &Cli, name: &Name, id: &str, interface: Interface) -> Result<Found, String> {
    let by = Deadline::after(START_TIMEOUT);
    let mut started = None;
    loop {
        let Some(instance) = instance(cli, id)? else {
            return Err(format!(
                "controller `{name}`, {id}, is no longer there: run the command again"
            ));
        };
        match instance.state.name {
            State::Running => return answering(name, instance, interface, started),
            State::Stopped if started.is_none() => {
                say(format_args!(
                    "starting controller `{name}`, {id}, which is stopped"
                ));
                start(cli, id)?;
                started = Some(Instant::now());
                continue;
            }
            // On its way to running, or to being stopped, which a start then follows.
            State::Pending | State::Stopping | State::Stopped => {}
            state @ (State::ShuttingDown | State::Terminated) => {
                return Err(format!(
                    "controller `{name}`, {id}, is {state}: run the command again"
                ));
            }
        }
        if by.remaining().is_none() {
            return Err(format!(
                "controller `{name}`, {id}, is {} after {} s: expected it to run by then",
                instance.state.name,
                START_TIMEOUT.as_secs()
            ));
        }
        thread::sleep(START_POLL);
    }
}

/// The state of instance `id` and its address, or `None` once EC2 has forgotten it.
pub fn state(
    cli: &Cli,
    id: &str,
    interface: Interface,
) -> Result<Option<(State, Option<IpAddr>)>, String> {
    let instance = instance(cli, id)?;
    Ok(instance.map(|instance| (instance.state.name, instance.address(interface))))
}

pub fn start(cli: &Cli, id: &str) -> Result<(), String> {
    let start = ["--instance-ids", id];
    cli.run(&CLIENT.start, &start, Bound::Call).map(drop)
}

impl Instance {
    fn address(&self, interface: Interface) -> Option<IpAddr> {
        match interface {
            Interface::PrivateIp => self.private_ip_address,
            Interface::PublicIp => self.public_ip_address,
        }
    }
}

fn instance(cli: &Cli, id: &str) -> Result<Option<Instance>, String> {
    let filter = format!("Name=instance-id,Values={id}");
    let found: Vec<Instance> = instances(cli, &CLIENT.describe, &filter)?;
    Ok(found.into_iter().next())
}

fn answering(
    name: &Name,
    instance: Instance,
    interface: Interface,
    started: Option<Instant>,
) -> Result<Found, String> {
    let address = instance.address(interface);
    let Instance {
        id,
        state: _,
        launch_time,
        private_ip_address: _,
        public_ip_address: _,
    } = instance;
    let Some(address) = address else {
        return Err(unaddressed(name, &id, interface));
    };
    let launched: Timestamp = launch_time.parse().map_err(|error| {
        format!(
            "the launch time that `aws ec2 describe-instances` printed, `{launch_time}`, isn't \
             a time: {error}"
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
            return Ok(Found {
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

pub fn unaddressed(name: &Name, id: &str, interface: Interface) -> String {
    let expected = match interface {
        Interface::PrivateIp => "the one of its subnet that `deploy/aws` gives it",
        Interface::PublicIp => "the one that EC2 gives it at each start, as `deploy/aws` asks",
    };
    format!(
        "controller `{name}`, {id}, runs with no {}: expected {expected}",
        interface.address()
    )
}

pub fn unanswered(error: &io::Error, interface: Interface) -> &'static str {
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

// A connection alone: a booting controller's `sshd` takes one before it admits logins, and one
// past `MaxStartups` sends no banner, "Not allowed at this time" in its place, so a login still has
// to be tried, as SkyPilot tries one after its probe:
// https://github.com/skypilot-org/skypilot/blob/052914aaccb29a9a2364dd73654f2e61f0af42a0/sky/provision/provisioner.py#L478-L515
// https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/sshd.c#L589-L639
pub fn answers(address: IpAddr) -> io::Result<()> {
    // The port of `sshd`, which `deploy/aws` admits.
    TcpStream::connect_timeout(&SocketAddr::new(address, 22), PROBE_TIMEOUT).map(drop)
}
