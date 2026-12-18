//! An exact-name stub resolver for a caller that owns the event loop.
//!
//! [`Resolver::system`] reads `/etc/hosts` aliases and the first three numeric
//! `nameserver` entries in `/etc/resolv.conf` once. Each file can hold up to 1 MiB.
//! No NSS plugins, search suffixes, resolver options or environment overrides apply.
//! Send ASCII hostnames, using Punycode where needed. A TLS caller must verify the
//! original hostname.
//!
//! Each server gets A and AAAA queries in parallel. A truncated UDP reply (512-byte
//! limit) switches to TCP (65,535 bytes). The recursive server supplies the full
//! answer, including up to 16 aliases. Each server gets up to five seconds in
//! each of two rounds, subject to the caller's deadline.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsFd, BorrowedFd};
use std::time::Duration;
use std::vec::IntoIter;

use crate::reactor::Interest;

mod linux;
mod packet;
use linux::Transport;
use packet::{Questions, Reply};

const SERVERS: usize = 3;
const ROUNDS: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(5);
// A lost answer for one family need not delay a usable address for the other.
const FAMILY_WAIT: Duration = Duration::from_millis(50);

pub struct Resolver {
    hosts: BTreeMap<String, Vec<IpAddr>>,
    servers: Vec<SocketAddr>,
}

pub enum Lookup {
    Ready(Vec<SocketAddr>),
    Pending(Query),
}

/// Watch the descriptor for [`Self::interest`] until [`Self::deadline`].
/// Drop the query to cancel it.
pub struct Query {
    servers: IntoIter<SocketAddr>,
    transport: Transport,
    questions: Box<Questions>,
    by: Duration,
    until: Duration,
}

impl Resolver {
    pub fn system() -> io::Result<Self> {
        let config = read("/etc/resolv.conf")?;
        let servers = config.lines().filter_map(|line| {
            let mut words = line.split_ascii_whitespace();
            if words.next()? != "nameserver" {
                return None;
            }
            Some(SocketAddr::new(words.next()?.parse().ok()?, 53))
        });
        Ok(configured(&read("/etc/hosts")?, servers))
    }

    /// Use a supplied hosts file and recursive servers, in preference order.
    pub fn new(hosts: &str, servers: &[SocketAddr]) -> Self {
        configured(hosts, servers.iter().copied())
    }

    /// IP literals and hosts entries resolve without a socket. All times are absolute
    /// readings of the caller's monotonic clock.
    pub fn start(&self, host: &str, port: u16, now: Duration, by: Duration) -> io::Result<Lookup> {
        if now >= by {
            return Err(ErrorKind::TimedOut.into());
        }
        let literal = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(ip) = literal.parse() {
            return Ok(Lookup::Ready(vec![SocketAddr::new(ip, port)]));
        }
        let host = host.trim_suffix('.');
        let key = host.to_ascii_lowercase();
        if key == "localhost" || key.ends_with(".localhost") {
            return Ok(Lookup::Ready(vec![
                (Ipv4Addr::LOCALHOST, port).into(),
                (Ipv6Addr::LOCALHOST, port).into(),
            ]));
        }
        if let Some(ips) = self.hosts.get(&key) {
            let addresses: Vec<SocketAddr> =
                ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect();
            return Ok(Lookup::Ready(interleave(addresses)));
        }
        let questions = Box::new(Questions::try_new(host, port, linux::ids()?)?);
        let mut servers = self.servers.repeat(ROUNDS).into_iter();
        let transport = next(&mut servers, ErrorKind::AddrNotAvailable.into())?;
        Ok(Lookup::Pending(Query {
            servers,
            transport,
            questions,
            by,
            until: now.saturating_add(TIMEOUT).min(by),
        }))
    }
}

// A dialer may bound the number of attempts. Give both address families
// a turn before trying a second address from either family.
fn interleave(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addresses.first() else {
        return addresses;
    };
    let preferred = |address: &&SocketAddr| address.is_ipv4() == first.is_ipv4();
    let primary = addresses.iter().filter(preferred);
    let mut other = addresses
        .iter()
        .filter(|address| !preferred(address))
        .peekable();
    if other.peek().is_none() {
        return addresses;
    }
    let mut ordered = Vec::with_capacity(addresses.len());
    for address in primary {
        ordered.push(*address);
        ordered.extend(other.next().copied());
    }
    ordered.extend(other.copied());
    ordered
}

fn configured(hosts: &str, servers: impl Iterator<Item = SocketAddr>) -> Resolver {
    let mut aliases = BTreeMap::<String, Vec<IpAddr>>::new();
    for line in hosts.lines() {
        let mut words = line
            .split_once('#')
            .map_or(line, |(s, _)| s)
            .split_ascii_whitespace();
        let Some(ip) = words.next().and_then(|ip| ip.parse().ok()) else {
            continue;
        };
        for name in words {
            let name = name.trim_suffix('.').to_ascii_lowercase();
            aliases.entry(name).or_default().push(ip);
        }
    }
    Resolver {
        hosts: aliases,
        servers: servers.take(SERVERS).collect(),
    }
}

fn read(path: &str) -> io::Result<String> {
    const MAX_BYTES: u64 = 1024 * 1024;
    let file = match File::open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        result => result?,
    };
    let mut text = String::new();
    if file.take(MAX_BYTES + 1).read_to_string(&mut text)? as u64 > MAX_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("{path} exceeds 1 MiB"),
        ));
    }
    Ok(text)
}

fn next(servers: &mut IntoIter<SocketAddr>, mut error: io::Error) -> io::Result<Transport> {
    for server in servers {
        match Transport::udp(server) {
            Ok(socket) => return Ok(socket),
            Err(e) => error = e,
        }
    }
    Err(error)
}

impl AsFd for Query {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.transport.as_fd()
    }
}

impl Query {
    pub fn interest(&self) -> Interest {
        self.transport.interest()
    }

    pub fn deadline(&self) -> Duration {
        self.until
    }

    /// Advance once on readiness or timeout. Remove the registration first, as a retry
    /// may change the descriptor. Register again only on `Ok(None)`.
    pub fn advance(&mut self, now: Duration) -> io::Result<Option<Vec<SocketAddr>>> {
        if now >= self.by {
            return Err(ErrorKind::TimedOut.into());
        }
        if now >= self.until {
            return self.retry(now, ErrorKind::TimedOut.into());
        }
        let reply = match self.transport.exchange(&self.questions) {
            Ok(Some(bytes)) => self.questions.receive(bytes),
            Ok(None) => return Ok(None),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                return Ok(None);
            }
            Err(e) => return self.retry(now, e),
        };
        match reply {
            Reply::Ignore => {}
            Reply::Truncated => match self.transport.tcp() {
                Ok(stream) => self.transport = stream,
                Err(e) => return self.retry(now, e),
            },
            Reply::Retry => return self.retry(now, io::Error::other("DNS server failed")),
            Reply::Pending => {
                if self.questions.answered() {
                    self.until = self.until.min(now.saturating_add(FAMILY_WAIT));
                }
            }
            Reply::Complete => return self.questions.finish().map(Some),
        }
        Ok(None)
    }

    fn retry(&mut self, now: Duration, error: io::Error) -> io::Result<Option<Vec<SocketAddr>>> {
        if self.questions.answered() {
            return self.questions.finish().map(Some);
        }
        self.transport = next(&mut self.servers, error)?;
        self.until = self.by.min(now.saturating_add(TIMEOUT));
        self.questions.retry();
        Ok(None)
    }
}
