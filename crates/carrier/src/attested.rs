//! A private sandbox dials a shared address and presents an attestation.
//! Only its provider can decide whether the proof and peer address match.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::rc::Rc;
use std::time::Duration;

use schema::frame;
use schema::sandbox::{
    Admission, Attestation, AttestationDecoder, PRESENTATION_TIMEOUT, Presented, PrivateDial,
    read_admission, write_presentation,
};
use stdx::Deadline;
use stdx::net::Socket as _;
use stdx::reactor::Interest;
use tls::streams::Watch as _;

use crate::socket::Poll;
use crate::{Carried, context};

const MAX_PRESENTATIONS: usize = 100;
const MAX_REASONS: usize = 4;
const LISTENER: u64 = u64::MAX - 2;
type Check = Box<dyn Fn(&Attestation, IpAddr) -> Result<(), String>>;

/// The TCP address of a run's [`Listener`], which it binds and its sandboxes dial.
///
/// It is any address but an unspecified one, such as `0.0.0.0`, or `[::ffff:0.0.0.0]`, its
/// IPv4-mapped form, which a listener binds but no sandbox can dial. The port is the one that the
/// network admits sandboxes on, or 0, for one that the kernel picks as the listener binds, which
/// the listener's dials then name: 0 suits the loopback, or a network that admits the kernel's
/// ephemeral range.
#[derive(Clone, Copy, Debug)]
pub struct GatewayAddress(SocketAddr);

impl TryFrom<SocketAddr> for GatewayAddress {
    type Error = String;

    fn try_from(address: SocketAddr) -> Result<Self, Self::Error> {
        if address.ip().to_canonical().is_unspecified() {
            return Err(format!(
                "the gateway's address {address} is unspecified, which no sandbox can dial: name \
                 the address its sandboxes dial"
            ));
        }
        Ok(Self(address))
    }
}

#[derive(Debug)]
pub struct Listener {
    gateway: SocketAddr,
    socket: TcpListener,
}

impl Listener {
    pub fn bind(address: &GatewayAddress) -> io::Result<Self> {
        let GatewayAddress(address) = *address;
        let socket = TcpListener::bind(address).map_err(|error| {
            context(
                format_args!("the private listener can't bind {address}"),
                &error,
            )
        })?;
        let gateway = socket.local_addr()?;
        socket.set_nonblocking(true)?;
        Ok(Self { gateway, socket })
    }

    /// Drive admission on the same poller as the resulting sessions.
    pub fn attach(self, poll: &mut Poll) -> io::Result<Admissions> {
        let socket = Rc::new(self.socket);
        poll.presentation(LISTENER, socket.clone(), Interest::Read)?;
        Ok(Admissions {
            socket,
            retry: None,
            gateway: self.gateway,
            registrations: BTreeMap::new(),
            last_id: None,
            peers: BTreeMap::new(),
            next: Poll::FIRST_PRIVATE,
            changed: false,
        })
    }
}

/// Dials the gateway at `gateway`, once, presents `attestation`, and returns the connection once
/// the gateway admits it: the sandbox's half.
///
/// One dial, as at a socket: the gateway listens before the sandbox starts, so a retry would meet
/// no gateway that this dial missed, and the kernel's own retries of the handshake ride out lost
/// packets. A failure then ends the sandbox's start before the start's deadline, with the reason,
/// which the sandbox's console keeps. It waits for the admission as long as it takes: the gateway
/// admits it only once the sandbox's create has returned, and closes the connection at its start's
/// deadline.
pub fn dial(gateway: SocketAddr, attestation: &Attestation) -> Result<Carried, String> {
    let failed =
        |what: &str, error: &dyn std::fmt::Display| format!("{what} {gateway} failed: {error}");
    let stream = TcpStream::connect(gateway)
        .map_err(|error| failed("connecting to the gateway at", &error))?;
    stdx::net::set_options(&stream)
        .map_err(|error| failed("setting the options of the connection to", &error))?;
    let presenting = "presenting the attestation to the gateway at";
    write_presentation(&mut &stream, Presented::Attestation(attestation))
        .map_err(|error| failed(presenting, &error))?;
    let admission = read_admission(&mut &stream).map_err(|error| failed(presenting, &error));
    match admission? {
        Some(Admission::Admitted) => Ok(Carried::tcp(stream)),
        Some(Admission::Refused { message }) => Err(failed(
            presenting,
            &format!("it refused the attestation: {message}"),
        )),
        None => {
            let closed = "it closed the connection before it answered: expected it to admit or \
                          refuse the attestation";
            Err(failed(presenting, &closed))
        }
    }
}

fn said_no(reasons: &BTreeSet<String>) -> String {
    let expected = "expected the attestation of a sandbox whose start waits, presented once";
    let mut said: Vec<&str> = reasons
        .iter()
        .take(MAX_REASONS)
        .map(String::as_str)
        .collect();
    let more = format!("{} more", reasons.len().saturating_sub(MAX_REASONS));
    if reasons.len() > MAX_REASONS {
        said.push(&more);
    }
    if said.is_empty() {
        return format!(
            "the attestation opens no session, as no sandbox's start waits: {expected}"
        );
    }
    format!(
        "the attestation opens no session: {}: {expected}",
        said.join("; ")
    )
}

/// The shared listener, partial presentations and registrations for one poller.
pub struct Admissions {
    socket: Rc<TcpListener>,
    retry: Option<Deadline>,
    gateway: SocketAddr,
    registrations: BTreeMap<u64, Registration>,
    last_id: Option<u64>,
    peers: BTreeMap<u64, Peer>,
    next: u64,
    changed: bool,
}

struct Registration {
    by: Deadline,
    check: Option<Installed>,
    refused: Option<String>,
}

struct Installed {
    verify: Check,
    selected: Option<u64>,
}

struct Peer {
    stream: Rc<TcpStream>,
    ip: IpAddr,
    state: State,
}

enum State {
    Reading(AttestationDecoder, Deadline),
    Checking(Proof),
    Writing {
        bytes: Vec<u8>,
        sent: usize,
        admitted: Option<u64>,
        by: Deadline,
    },
}

struct Proof {
    attestation: Attestation,
    unchecked: Vec<u64>,
    refused: BTreeMap<u64, String>,
}

/// Only a fully written admission yields a stream.
pub struct Met {
    pub id: u64,
    pub stream: io::Result<TcpStream>,
}

impl Admissions {
    /// Register before telling the provider to create the sandbox. A peer can
    /// finish presenting while its provider is still preparing its check.
    pub fn issue(&mut self, id: u64, by: Deadline) -> io::Result<PrivateDial> {
        // An earlier proof can still name a withdrawn ID among its candidates.
        if self.last_id.is_some_and(|last| id <= last) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private registration IDs must increase",
            ));
        }
        self.last_id = Some(id);
        let Entry::Vacant(slot) = self.registrations.entry(id) else {
            unreachable!("private registration IDs strictly increase")
        };
        slot.insert(Registration {
            by,
            check: None,
            refused: None,
        });
        Ok(PrivateDial {
            gateway: self.gateway,
        })
    }

    /// The check must be fast. Its refusal can be sent to an untrusted peer.
    pub fn check(&mut self, id: u64, check: Check) -> io::Result<()> {
        let start = self
            .registrations
            .get_mut(&id)
            .ok_or(io::ErrorKind::NotFound)?;
        if start.check.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        start.check = Some(Installed {
            verify: check,
            selected: None,
        });
        self.changed = true;
        Ok(())
    }

    /// Withdraw the registration and any connection selected for it.
    pub fn cancel(&mut self, poll: &mut Poll, id: u64) -> io::Result<()> {
        let Some(start) = self.registrations.remove(&id) else {
            return Ok(());
        };
        if let Some(token) = start.check.and_then(|check| check.selected) {
            poll.close(token)?;
            self.peers.remove(&token);
        }
        self.changed = true;
        Ok(())
    }

    pub fn timeout(&self, upper: Duration) -> Duration {
        if self.changed {
            return Duration::ZERO;
        }
        let pending = self.registrations.values().map(|start| start.by);
        let peers = self.peers.values().filter_map(|peer| match peer.state {
            State::Reading(_, by) | State::Writing { by, .. } => Some(by),
            State::Checking(_) => None,
        });
        pending
            .chain(peers)
            .chain(self.retry)
            .fold(upper, |bound, by| {
                bound.min(by.remaining().unwrap_or_default())
            })
    }

    /// Consume private readiness, leaving all other IDs in place.
    pub fn advance(&mut self, poll: &mut Poll, ready: &mut Vec<u64>) -> io::Result<Vec<Met>> {
        let mut met = Vec::new();
        self.expire(poll, &mut met)?;
        if self.retry.is_some_and(|by| by.remaining().is_none()) {
            poll.presentation(LISTENER, self.socket.clone(), Interest::Read)?;
            self.retry = None;
        }
        for token in ready.extract_if(.., |id| (Poll::FIRST_PRIVATE..=LISTENER).contains(id)) {
            if token == LISTENER {
                self.accept(poll)?;
            } else if let Some(matched) = self.progress(poll, token)? {
                met.push(matched);
            }
        }
        if std::mem::take(&mut self.changed) {
            for (&token, peer) in &mut self.peers {
                peer.match_proof(poll, token, &mut self.registrations)?;
            }
        }
        Ok(met)
    }

    fn progress(&mut self, poll: &mut Poll, token: u64) -> io::Result<Option<Met>> {
        let Some(mut peer) = self.peers.remove(&token) else {
            return Ok(None);
        };
        match &mut peer.state {
            State::Reading(decoder, _) => {
                let read = decoder.read(&mut Input(&peer.stream));
                if !matches!(&read, Err(error) if pending(error)) {
                    poll.close(token)?;
                    match read {
                        Ok(Some(attestation)) => {
                            // Later registrations are ineligible, even on a replay.
                            peer.state = State::Checking(Proof {
                                attestation,
                                unchecked: self.registrations.keys().copied().collect(),
                                refused: BTreeMap::new(),
                            });
                            self.changed = true;
                        }
                        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                            peer.refuse(poll, token, error.to_string())?;
                        }
                        _ => return Ok(None),
                    }
                }
            }
            State::Writing {
                bytes,
                sent,
                admitted,
                ..
            } => {
                let result = match peer.stream.try_write(&bytes[*sent..]) {
                    Err(error) if pending(&error) => None,
                    Err(error) => Some(Err(error)),
                    Ok(0) => Some(Err(io::ErrorKind::WriteZero.into())),
                    Ok(n) => {
                        *sent += n;
                        (*sent == bytes.len()).then_some(Ok(()))
                    }
                };
                if let Some(result) = result {
                    poll.close(token)?;
                    return Ok(admitted.map(|id| {
                        self.registrations.remove(&id);
                        Met {
                            id,
                            stream: result.and_then(|()| {
                                Rc::try_unwrap(peer.stream).map_err(|_| {
                                    io::Error::other("the poller retained an admitted stream")
                                })
                            }),
                        }
                    }));
                }
            }
            State::Checking(_) => {}
        }
        self.peers.insert(token, peer);
        Ok(None)
    }

    fn accept(&mut self, poll: &mut Poll) -> io::Result<()> {
        let (stream, address) = match self.socket.accept() {
            Ok(pair) => pair,
            Err(error) if pending(&error) || error.kind() == io::ErrorKind::ConnectionAborted => {
                return Ok(());
            }
            Err(_) => {
                // A full descriptor table can leave the listener readable.
                // Back off without holding up already connected peers.
                poll.close(LISTENER)?;
                self.retry = Some(Deadline::after(Duration::from_millis(10)));
                return Ok(());
            }
        };
        if self.peers.len() >= MAX_PRESENTATIONS || stdx::net::set_options(&stream).is_err() {
            return Ok(());
        }
        if self.next == LISTENER {
            return Err(io::Error::other("private socket IDs exhausted"));
        }
        let token = self.next;
        self.next += 1;
        let stream = Rc::new(stream);
        poll.presentation(token, stream.clone(), Interest::Read)?;
        let state = State::Reading(
            AttestationDecoder::default(),
            Deadline::after(PRESENTATION_TIMEOUT),
        );
        self.peers.insert(
            token,
            Peer {
                stream,
                ip: address.ip().to_canonical(),
                state,
            },
        );
        Ok(())
    }

    fn expire(&mut self, poll: &mut Poll, met: &mut Vec<Met>) -> io::Result<()> {
        let expired: Vec<_> = self
            .registrations
            .iter()
            .filter_map(|(&id, r)| r.by.remaining().is_none().then_some(id))
            .collect();
        for id in expired {
            let error = self.registrations[&id].timeout();
            self.cancel(poll, id)?;
            met.push(Met {
                id,
                stream: Err(error),
            });
        }
        let expired: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(&token, peer)| match peer.state {
                State::Reading(_, by)
                | State::Writing {
                    admitted: None, by, ..
                } if by.remaining().is_none() => Some(token),
                _ => None,
            })
            .collect();
        for token in expired {
            poll.close(token)?;
            self.peers.remove(&token);
        }
        Ok(())
    }
}

impl Registration {
    fn timeout(&self) -> io::Error {
        let last = self
            .refused
            .as_ref()
            .map(|reason| {
                format!(", and it refused the last attestation that none admitted: {reason}")
            })
            .unwrap_or_default();
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "no attestation that the sandbox's check admits came by the deadline{last}: expected the sandbox to present it while the deadline lasts"
            ),
        )
    }
}

impl Proof {
    fn decide(
        &mut self,
        token: u64,
        ip: IpAddr,
        starts: &mut BTreeMap<u64, Registration>,
    ) -> Option<Result<u64, String>> {
        // Each installed check sees this proof at most once. Keep only the starts
        // whose provider has yet to return.
        for id in std::mem::take(&mut self.unchecked) {
            let Some(start) = starts.get_mut(&id) else {
                continue;
            };
            let Some(check) = &mut start.check else {
                self.unchecked.push(id);
                continue;
            };
            match (check.verify)(&self.attestation, ip) {
                Err(reason) => { self.refused.insert(id, reason); }
                Ok(()) if check.selected.is_some() => return Some(Err(
                    "the attestation was presented already, on another connection: expected it once, as it opens one session".into()
                )),
                Ok(()) => {
                    check.selected = Some(token);
                    return Some(Ok(id));
                }
            }
        }
        if !self.unchecked.is_empty() {
            return None;
        }
        let mut reasons = BTreeSet::new();
        for (id, reason) in std::mem::take(&mut self.refused) {
            reasons.insert(reason.clone());
            if let Some(start) = starts.get_mut(&id) {
                start.refused = Some(reason);
            }
        }
        Some(Err(said_no(&reasons)))
    }
}

impl Peer {
    fn match_proof(
        &mut self,
        poll: &mut Poll,
        token: u64,
        starts: &mut BTreeMap<u64, Registration>,
    ) -> io::Result<()> {
        let State::Checking(proof) = &mut self.state else {
            return Ok(());
        };
        let id = match proof.decide(token, self.ip, starts) {
            None => return Ok(()),
            Some(Err(reason)) => return self.refuse(poll, token, reason),
            Some(Ok(id)) => id,
        };
        self.state = State::Writing {
            bytes: frame::encode(&Admission::Admitted, &[])?,
            sent: 0,
            admitted: Some(id),
            by: starts[&id].by,
        };
        poll.presentation(token, self.stream.clone(), Interest::Write)
    }

    fn refuse(&mut self, poll: &mut Poll, token: u64, message: String) -> io::Result<()> {
        let bytes = frame::encode(&Admission::Refused { message }, &[]).or_else(|_| {
            frame::encode(
                &Admission::Refused {
                    message: "the attestation opens no session".into(),
                },
                &[],
            )
        })?;
        self.state = State::Writing {
            bytes,
            sent: 0,
            admitted: None,
            by: Deadline::after(PRESENTATION_TIMEOUT),
        };
        poll.presentation(token, self.stream.clone(), Interest::Write)
    }
}

struct Input<'a>(&'a TcpStream);

impl Read for Input<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(bytes)
    }
}

fn pending(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}
