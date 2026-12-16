//! Outgoing connections share DNS, address fallback and readiness handling.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::os::fd::AsFd;
use std::rc::Rc;
use std::time::Duration;
use std::vec::IntoIter;

use stdx::net::dns::{Lookup, Query, Resolver};
use stdx::reactor::{Interest, Poll};

use crate::{Client, Transport};

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Hold each descriptor until `close` releases it. Closing a missing token succeeds.
pub trait Watch {
    fn observe(&mut self, token: u64, fd: Rc<dyn AsFd>, interest: Interest) -> io::Result<()>;
    fn interest(&mut self, token: u64, interest: Interest) -> io::Result<()>;
    fn close(&mut self, token: u64) -> io::Result<()>;
}

impl Watch for Poll<Rc<dyn AsFd>> {
    fn observe(&mut self, token: u64, fd: Rc<dyn AsFd>, interest: Interest) -> io::Result<()> {
        self.add(token, fd, interest)
    }

    fn interest(&mut self, token: u64, interest: Interest) -> io::Result<()> {
        Poll::interest(self, token, interest)
    }

    fn close(&mut self, token: u64) -> io::Result<()> {
        self.remove(token).map(drop)
    }
}

/// Literal IPs bypass the resolver even when loading the snapshot failed.
#[derive(Clone, Copy)]
pub enum Dns<'a> {
    System,
    Snapshot(&'a io::Result<Resolver>),
}

impl<'a> Dns<'a> {
    fn snapshot(self) -> io::Result<Option<&'a Resolver>> {
        match self {
            Self::System => Ok(None),
            Self::Snapshot(Ok(resolver)) => Ok(Some(resolver)),
            Self::Snapshot(Err(error)) => Err(match error.raw_os_error() {
                Some(code) => io::Error::from_raw_os_error(code),
                None => io::Error::new(error.kind(), error.to_string()),
            }),
        }
    }

    fn lookup(self, host: &str, port: u16, now: Duration, by: Duration) -> io::Result<Lookup> {
        match self.snapshot()? {
            Some(resolver) => resolver.start(host, port, now, by),
            None => Resolver::system()?.start(host, port, now, by),
        }
    }
}

pub struct Streams<'a> {
    tokens: std::ops::Range<u64>,
    dns: Dns<'a>,
    connect_timeout: Duration,
    peers: BTreeMap<u64, Peer>,
}

#[derive(Clone, Copy)]
pub struct Destination<'a> {
    pub host: &'a str,
    pub port: u16,
    pub client: Option<&'a Client>,
}

enum Peer {
    Resolving {
        query: Rc<Query>,
        server: Option<Server>,
        by: Duration,
        connect_timeout: Duration,
    },
    Connecting {
        transport: Transport,
        addresses: Addresses,
        until: Duration,
    },
    Open(Stream),
}

struct Server {
    client: Client,
    name: String,
}

struct Addresses {
    remaining: IntoIter<SocketAddr>,
    server: Option<Server>,
    by: Duration,
}

struct Stream {
    transport: Transport,
    ready: bool,
    requested: Option<Interest>,
    registered: Option<Interest>,
}

impl<'a> Streams<'a> {
    /// Reserve a disjoint range of poll tokens. Stream `id` uses `tokens.start + id`.
    pub fn new(tokens: std::ops::Range<u64>, dns: Dns<'a>) -> Self {
        Self {
            tokens,
            dns,
            connect_timeout: CONNECT_TIMEOUT,
            peers: BTreeMap::new(),
        }
    }

    /// Fail before a retry loop if the shared resolver could not be loaded.
    pub fn check_resolver(&self) -> io::Result<()> {
        self.dns.snapshot().map(drop)
    }

    /// Bound the time after resolution across address attempts and TLS negotiation.
    #[must_use]
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    pub fn open(
        &mut self,
        poll: &mut impl Watch,
        id: u64,
        destination: Destination<'_>,
        now: Duration,
        by: Duration,
    ) -> io::Result<()> {
        let token = self
            .tokens
            .start
            .checked_add(id)
            .filter(|token| self.tokens.contains(token))
            .ok_or(ErrorKind::InvalidInput)?;
        let std::collections::btree_map::Entry::Vacant(entry) = self.peers.entry(id) else {
            return Err(ErrorKind::AlreadyExists.into());
        };
        let Destination { host, port, client } = destination;
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let server = client.map(|client| Server {
            client: client.clone(),
            name: host.to_owned(),
        });
        let lookup = match host.parse() {
            Ok(ip) => Lookup::Ready(vec![SocketAddr::new(ip, port)]),
            Err(_) => {
                self.dns
                    .lookup(host, port, now, by.min(now.saturating_add(RESOLVE_TIMEOUT)))?
            }
        };
        let peer = match lookup {
            Lookup::Ready(addresses) => connect(addresses, server, now, by, self.connect_timeout)?,
            Lookup::Pending(query) => Peer::Resolving {
                query: Rc::new(query),
                server,
                by,
                connect_timeout: self.connect_timeout,
            },
        };
        peer.register(poll, token)?;
        entry.insert(peer);
        Ok(())
    }

    pub fn secure(&mut self, id: u64, client: &Client, name: &str) -> io::Result<()> {
        let stream = self.stream(id)?;
        stream.transport.secure(client, name)?;
        stream.requested = Some(Interest::Read);
        Ok(())
    }

    pub fn read(&mut self, id: u64, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream(id)?.transport.read(bytes)
    }

    pub fn write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        self.stream(id)?.transport.write(bytes)
    }

    pub fn watch(&mut self, id: u64, requested: Option<Interest>) -> io::Result<()> {
        self.stream(id)?.requested = requested;
        Ok(())
    }

    fn stream(&mut self, id: u64) -> io::Result<&mut Stream> {
        match self.peers.get_mut(&id).ok_or(ErrorKind::NotFound)? {
            Peer::Open(stream) => Ok(stream),
            Peer::Resolving { .. } | Peer::Connecting { .. } => Err(ErrorKind::WouldBlock.into()),
        }
    }

    pub fn close(&mut self, poll: &mut impl Watch, id: u64) -> io::Result<()> {
        if self.peers.remove(&id).is_some() {
            poll.close(self.tokens.start + id)?;
        }
        Ok(())
    }

    pub fn prepare(
        &mut self,
        poll: &mut impl Watch,
        now: Duration,
        mut timeout: Duration,
    ) -> io::Result<Duration> {
        for (&id, peer) in &mut self.peers {
            if let Peer::Open(stream) = peer {
                stream.register(poll, self.tokens.start + id)?;
            }
            if let Some(by) = peer.deadline() {
                timeout = timeout.min(by.saturating_sub(now));
            }
        }
        Ok(timeout)
    }

    pub fn advance(
        &mut self,
        poll: &mut impl Watch,
        now: Duration,
        events: &mut Vec<u64>,
    ) -> io::Result<BTreeMap<u64, io::Result<()>>> {
        let mut ready = BTreeMap::new();
        // A timer or buffered plaintext can coincide with socket readiness.
        let mut ids: BTreeSet<_> = events
            .extract_if(.., |token| self.tokens.contains(token))
            .map(|token| token - self.tokens.start)
            .collect();
        ids.extend(
            self.peers.iter().filter_map(|(&id, peer)| {
                peer.deadline().is_some_and(|by| now >= by).then_some(id)
            }),
        );
        for id in ids {
            let token = self.tokens.start + id;
            let Some(peer) = self.peers.remove(&id) else {
                // A cancellation can withdraw another descriptor in this poll batch.
                continue;
            };
            // DNS and address retries can replace the descriptor.
            if !matches!(peer, Peer::Open(_)) {
                poll.close(token)?;
            }
            match peer.advance(now) {
                Ok(next) => {
                    if let Peer::Open(stream) = &next {
                        if stream.requested.is_some() && stream.ready {
                            ready.insert(id, Ok(()));
                        }
                    } else {
                        next.register(poll, token)?;
                    }
                    self.peers.insert(id, next);
                }
                Err(error) => {
                    poll.close(token)?;
                    ready.insert(id, Err(error));
                }
            }
        }
        Ok(ready)
    }
}

impl Peer {
    fn deadline(&self) -> Option<Duration> {
        match self {
            Self::Resolving { query, .. } => Some(query.deadline()),
            Self::Connecting { until, .. } => Some(*until),
            Self::Open(stream) => {
                (matches!(stream.requested, Some(Interest::Read | Interest::Both))
                    && stream.transport.readable())
                .then_some(Duration::ZERO)
            }
        }
    }

    fn register(&self, poll: &mut impl Watch, token: u64) -> io::Result<()> {
        match self {
            Self::Resolving { query, .. } => poll.observe(token, query.clone(), query.interest()),
            Self::Connecting { transport, .. } => poll.observe(
                token,
                transport.socket(),
                transport.interest(Interest::Write),
            ),
            Self::Open(_) => Ok(()),
        }
    }

    fn advance(self, now: Duration) -> io::Result<Self> {
        match self {
            Self::Resolving {
                mut query,
                server,
                by,
                connect_timeout,
            } => {
                let resolver = Rc::get_mut(&mut query)
                    .ok_or_else(|| io::Error::other("the poller retained a DNS query"))?;
                match resolver.advance(now)? {
                    Some(addresses) => connect(addresses, server, now, by, connect_timeout),
                    None => Ok(Self::Resolving {
                        query,
                        server,
                        by,
                        connect_timeout,
                    }),
                }
            }
            Self::Connecting {
                mut transport,
                addresses,
                until,
            } => {
                if now >= until {
                    return addresses.next(now, ErrorKind::TimedOut.into());
                }
                match transport.advance() {
                    Ok(true) => Ok(Self::Open(Stream {
                        transport,
                        ready: true,
                        requested: Some(Interest::Both),
                        registered: None,
                    })),
                    Ok(false) => Ok(Self::Connecting {
                        transport,
                        addresses,
                        until,
                    }),
                    Err(error) if retry(&error) => addresses.next(now, error),
                    Err(error) => Err(error),
                }
            }
            Self::Open(mut stream) => {
                stream.ready = stream.transport.advance()?;
                Ok(Self::Open(stream))
            }
        }
    }
}

impl Stream {
    fn register(&mut self, poll: &mut impl Watch, token: u64) -> io::Result<()> {
        let interest = match self.requested {
            Some(requested) => Some(self.transport.interest(requested)),
            // The caller can pause reads while the last TLS record still needs sending.
            None if self.transport.interest(Interest::Read) == Interest::Both => {
                Some(Interest::Write)
            }
            None => None,
        };
        if self.registered != interest {
            match (self.registered, interest) {
                (None, Some(want)) => poll.observe(token, self.transport.socket(), want)?,
                (Some(_), Some(want)) => poll.interest(token, want)?,
                (_, None) => poll.close(token)?,
            }
            self.registered = interest;
        }
        Ok(())
    }
}

fn connect(
    mut addresses: Vec<SocketAddr>,
    server: Option<Server>,
    now: Duration,
    by: Duration,
    timeout: Duration,
) -> io::Result<Peer> {
    addresses.truncate(16);
    Addresses {
        remaining: addresses.into_iter(),
        server,
        by: by.min(now.saturating_add(timeout)),
    }
    .next(now, ErrorKind::AddrNotAvailable.into())
}

impl Addresses {
    fn next(mut self, now: Duration, mut error: io::Error) -> io::Result<Peer> {
        if now >= self.by {
            return Err(ErrorKind::TimedOut.into());
        }
        let tls = self
            .server
            .as_ref()
            .map(|server| (&server.client, server.name.as_str()));
        while let Some(address) = self.remaining.next() {
            match Transport::connect(address, tls) {
                Ok(transport) => {
                    // Reserve time for the other family when the first route is silent.
                    let until = if self.remaining.len() == 0 {
                        self.by
                    } else {
                        now + self.by.saturating_sub(now) / 2
                    };
                    return Ok(Peer::Connecting {
                        transport,
                        addresses: self,
                        until,
                    });
                }
                Err(e) if retry(&e) => error = e,
                Err(e) => return Err(e),
            }
        }
        Err(error)
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused
            | ErrorKind::AddrNotAvailable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::TimedOut
    )
}
