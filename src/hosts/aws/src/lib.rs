pub mod client;
mod controller_instances;
pub mod deployment;
mod gateway_ports;
mod iam;
mod idle;
mod release;

use std::fs;
use std::net::Ipv4Addr;

use gateway_ports::GATEWAY_PORTS;
use host::settings::{Envelopes, Version};
pub use iam::{HOST, JOB, Principal, policy};
pub use idle::{IDLE, idle};
pub use release::{install_links, mark_converged, release};
use stdx::Context as _;

pub const ENVELOPES: Envelopes = Envelopes {
    deployment: "deploy/aws",
    oldest: Version { major: 2, minor: 0 },
    newest: Version { major: 2, minor: 0 },
    update: "the controller's admin applies this release's deploy/aws, which writes them",
};

const _: () = assert!(ENVELOPES.one_major());

const IDLE_TIMER: &str = "pumpkin-idle.timer";

const RELEASE_TIMER: &str = "pumpkin-release.timer";

pub const UNITS: [(&str, &str); 4] = [
    ("pumpkin-idle.service", include_str!("pumpkin-idle.service")),
    (IDLE_TIMER, include_str!("pumpkin-idle.timer")),
    (
        "pumpkin-release.service",
        include_str!("pumpkin-release.service"),
    ),
    (RELEASE_TIMER, include_str!("pumpkin-release.timer")),
];

pub const TIMERS: [&str; 2] = [IDLE_TIMER, RELEASE_TIMER];

const PORT_RANGE: &str = "/proc/sys/net/ipv4/ip_local_port_range";

pub fn check_ports() -> Result<(), String> {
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

pub fn private_ipv4() -> Result<Ipv4Addr, String> {
    aws::imds::Imds::ec2().local_ipv4()
}

pub fn public_ipv4() -> Result<Ipv4Addr, String> {
    aws::imds::Imds::ec2().public_ipv4()
}
