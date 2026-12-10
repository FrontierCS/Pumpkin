//! The carrier of a container on a private network that the gateway's host is on.
//!
//! The container dials an address that every sandbox there dials ([`PrivateDial`]), and presents
//! an [`Attestation`] as it connects, which its provider checks.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{fmt, io};

use schema::frame;
use schema::sandbox::{
    Admission, Attestation, MAX_ATTESTATION_BYTES, PrivateDial, read_admission, read_presentation,
    write_presentation,
};
use stdx::Deadline;
use stdx::net::Until;

use crate::{Carried, POLL, Pending, Wait, context, lock};

// Bounds the threads that connections hold before they have presented an attestation that a check
// admits: the listener's address is open to whatever can reach it, and each connection holds a
// thread until its attestation is read and admitted or refused, or its time is up. Each of a run's
// sandboxes dials once, and presents as it connects, so a run needs far fewer. A presentation that
// no check admits keeps its thread while a registration issued before it awaits its check, until
// that registration's deadline, so presentations that no sandbox makes may hold every thread for
// as long as a create.
const MAX_PRESENTATIONS: usize = 100;

// Bounds the reasons that a refusal of a presentation that no check admits gives, of as many as the
// registrations that await one: checks that refuse alike give one reason, so a few show why.
const MAX_REASONS: usize = 4;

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

/// Listens at one address on a private network that every sandbox of a run dials.
///
/// It tells the sandboxes apart by the [`Attestation`] that each presents as it connects and the
/// address it comes from, which the check of each registration that it issued admits or not
/// ([`Unattested::admitting`]). The first registration whose check admits a presentation takes its
/// connection. It refuses a presentation that a registration admits after it has admitted another,
/// and one that no check admits, saying which; a presentation that no check admits while a
/// registration issued before it still awaits its check waits for that check, until the
/// registration's deadline. Dropping it stops the listening; connections already taken live on.
// A peer costs little until a check admits its presentation: at most its bytes and a thread, within
// its timeout and the deadlines of the registrations that await their checks, before the
// connection closes untold.
#[derive(Debug)]
pub struct Listener {
    gateway: SocketAddr,
    registry: Arc<Mutex<Registry>>,
    listening: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Registry {
    awaited: BTreeMap<u64, Awaited>,
    next: u64,
    presenting: usize,
    closed: bool,
}

#[derive(Debug)]
struct Awaited {
    // None until the registration is given its check.
    check: Option<Check>,
    // Until when a presentation that no check admits waits for this registration's check.
    by: Deadline,
    presented: Option<TcpStream>,
    // Why its check refused the last presentation that no check admitted, for its meeting to tell.
    refused: Option<String>,
}

type Admits = dyn Fn(&Attestation, IpAddr) -> Result<(), String> + Send;

struct Check(Box<Admits>);

impl fmt::Debug for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Check(..)")
    }
}

impl Listener {
    /// Binds `address`, and gives each connection `presents_within` to present its attestation
    /// ([`HELLO_TIMEOUT`](schema::sandbox::HELLO_TIMEOUT) is the protocol's), from when it takes
    /// the connection. Where the port of `address` is 0, the dials issued name the port that was
    /// bound.
    pub fn bind(address: &GatewayAddress, presents_within: Duration) -> io::Result<Self> {
        let GatewayAddress(address) = *address;
        let listener = TcpListener::bind(address).map_err(|error| {
            context(
                format_args!("the private listener can't bind {address}"),
                &error,
            )
        })?;
        let gateway = listener
            .local_addr()
            .map_err(|error| context("the private listener's address can't be read", &error))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| context("the private listener can't be made non-blocking", &error))?;
        let registry = Arc::new(Mutex::new(Registry::default()));
        let shared = Arc::clone(&registry);
        let listening = thread::Builder::new()
            .name("private".to_owned())
            .spawn(move || listen(&listener, &shared, presents_within))
            .map_err(|error| context("the private listener's thread didn't start", &error))?;
        Ok(Self {
            gateway,
            registry,
            listening: Some(listening),
        })
    }

    /// Issues the dial of one sandbox, and its registration, which awaits the check that admits
    /// the sandbox's attestation until `by`, and takes no connection until it has it.
    pub fn issue(&self, by: Deadline) -> (PrivateDial, Unattested) {
        let mut registry = lock(&self.registry);
        let number = registry.next;
        registry.next += 1;
        let awaited = Awaited {
            check: None,
            by,
            presented: None,
            refused: None,
        };
        registry.awaited.insert(number, awaited);
        let awaiting = Awaiting {
            registry: Arc::clone(&self.registry),
            number,
        };
        let dial = PrivateDial {
            gateway: self.gateway,
        };
        (dial, Unattested { awaiting })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        lock(&self.registry).closed = true;
        if let Some(listening) = self.listening.take()
            && listening.join().is_err()
        {
            unreachable!(
                "the private listener's thread panicked, though a panic aborts the process \
                 (`stdx::abort_on_panic`), so the thread never ends in one"
            )
        }
    }
}

/// A registration of a [`Listener`]'s that awaits the check that admits its sandbox's
/// attestation, which can be made only once the sandbox is created.
#[derive(Debug)]
pub struct Unattested {
    awaiting: Awaiting,
}

impl Unattested {
    /// Registers `check`, which says whether an attestation, from the address given, is this
    /// sandbox's, or why not, and returns the sandbox's meeting. The check is asked once of each
    /// presentation that no registration has taken, under the listener's lock, so it must return
    /// at once, as a check of a signature does.
    ///
    /// Its reason is told to the presenting sandbox, and to this registration's meeting, if no
    /// check admits the presentation; so that the checks that refuse one presentation give few
    /// reasons, its reason names nothing of its own sandbox's that the attestation doesn't.
    pub fn admitting(
        self,
        check: impl Fn(&Attestation, IpAddr) -> Result<(), String> + Send + 'static,
    ) -> Box<dyn Pending> {
        let Self { awaiting } = self;
        let mut registry = lock(&awaiting.registry);
        let Some(awaited) = registry.awaited.get_mut(&awaiting.number) else {
            unreachable!(
                "an unattested registration is not awaited, though it is from its issue until \
                 it drops, and only its meeting, which this makes, takes it"
            )
        };
        awaited.check = Some(Check(Box::new(check)));
        drop(registry);
        Box::new(awaiting)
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
    let failed = |what: &str, error: &dyn fmt::Display| format!("{what} {gateway} failed: {error}");
    let stream = TcpStream::connect(gateway)
        .map_err(|error| failed("connecting to the gateway at", &error))?;
    stdx::net::set_options(&stream)
        .map_err(|error| failed("setting the options of the connection to", &error))?;
    let presenting = "presenting the attestation to the gateway at";
    write_presentation(&mut &stream, attestation.bytes())
        .map_err(|error| failed(presenting, &error))?;
    // Unbuffered, as a frame is read to its end and no further, so that the hello follows it.
    let admission = read_admission(&mut &stream).map_err(|error| failed(presenting, &error));
    match admission? {
        Some(Admission::Admitted) => Ok(Carried::from(stream)),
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

fn listen(listener: &TcpListener, registry: &Arc<Mutex<Registry>>, timeout: Duration) {
    // The listener doesn't block, so that `closed` is seen.
    while !lock(registry).closed {
        match listener.accept() {
            Ok((stream, peer)) => {
                // As an IPv4 address, where a socket of both families gives it mapped to IPv6.
                let peer = peer.ip().to_canonical();
                admit(registry, stream, peer, timeout);
            }
            // None waits, or one was reset before it was taken, or the process has no file
            // descriptor to spare: each passes, and the kernel keeps the rest waiting.
            Err(_) => thread::sleep(POLL),
        }
    }
}

fn admit(registry: &Arc<Mutex<Registry>>, stream: TcpStream, peer: IpAddr, timeout: Duration) {
    let mut locked = lock(registry);
    // Past the bound the connection closes unread and untold: the peer may dial again.
    if locked.presenting >= MAX_PRESENTATIONS {
        return;
    }
    locked.presenting += 1;
    drop(locked);
    let reader = Arc::clone(registry);
    let spawned = thread::Builder::new()
        .name("presentation".to_owned())
        .spawn(move || register(&reader, stream, peer, timeout));
    // A thread that doesn't start drops its closure, which closes the connection.
    if spawned.is_err() {
        lock(registry).presenting -= 1;
    }
}

fn register(registry: &Mutex<Registry>, stream: TcpStream, peer: IpAddr, timeout: Duration) {
    // Only its own timeout ends the read: no meeting waits on it until a check admits it.
    let read = stdx::net::set_options(&stream)
        .map_err(|error| context("the connection's TCP options can't be set", &error))
        .and_then(|()| attestation(&stream, Deadline::after(timeout)));
    let unadmitted = match read {
        Ok(attestation) => present(registry, &attestation, peer, stream).err(),
        Err(error) => Some((stream, error)),
    };
    // No meeting waits on a connection that it doesn't admit, so its error goes no further. The
    // refusal gets a time of its own, as the presentation may have waited past its own for a check.
    if let Some((stream, error)) = unadmitted {
        refuse(&stream, Deadline::after(timeout), &error);
    }
    // Freed last, so that the threads reading presentations, or refusing them, stay within bounds.
    lock(registry).presenting -= 1;
}

/// The attestation that `stream` presents, read by `by`.
fn attestation(stream: &TcpStream, by: Deadline) -> io::Result<Attestation> {
    let read = read_presentation(&mut Until::new(stream, by), MAX_ATTESTATION_BYTES);
    match read {
        Ok(Some(presented)) => Attestation::try_from(presented)
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason)),
        Ok(None) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the sandbox closed the connection before it presented its attestation: expected it \
             to open the connection with one",
        )),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the sandbox closed the connection inside its first frame: expected a whole \
             presentation",
        )),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the sandbox connected but presented nothing in time: expected its sandboxd to \
             present its attestation as it connects, as a sandboxd built from the same Pumpkin \
             does",
        )),
        // Its message says why the gateway refuses the frame, as the sandbox is to be told.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(error),
        Err(error) => Err(context("the sandbox's presentation can't be read", &error)),
    }
}

/// Tells the sandbox at `stream` why its presentation is refused, by `by`, if the presentation
/// was wrong. After any other failure the connection can't be trusted to carry an answer.
fn refuse(stream: &TcpStream, by: Deadline, error: &io::Error) {
    if error.kind() != io::ErrorKind::InvalidData {
        return;
    }
    let refused = Admission::Refused {
        message: error.to_string(),
    };
    let _ = frame::write(&mut Until::new(stream, by), &refused, &[]);
}

/// Why a presentation that no check admits is refused, from the distinct `reasons` of the checks.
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

/// Gives `stream`, from `peer`, to the registration whose check admits `attestation`, or returns it
/// with why none does.
fn present(
    registry: &Mutex<Registry>,
    attestation: &Attestation,
    peer: IpAddr,
    stream: TcpStream,
) -> Result<(), (TcpStream, io::Error)> {
    // Each registration's check is asked once, as what it answers never changes: why each refused.
    let mut reasons = BTreeMap::new();
    // The presentation waits only for the checks of registrations issued before it was read, as a
    // sandbox's registration is issued before its create, so that later ones keep no connection.
    let issued = lock(registry).next;
    loop {
        // A check admits and its registration is given the connection under one lock, so no two
        // connections are given one.
        let mut locked = lock(registry);
        let mut unchecked = false;
        let mut admitting = None;
        for (&number, awaited) in &locked.awaited {
            let Some(Check(check)) = &awaited.check else {
                unchecked |= number < issued && awaited.by.remaining().is_some();
                continue;
            };
            if reasons.contains_key(&number) {
                continue;
            }
            match check(attestation, peer) {
                Ok(()) => {
                    admitting = Some(number);
                    break;
                }
                Err(reason) => {
                    reasons.insert(number, reason);
                }
            }
        }
        // The listener's drop ends the wait for a check.
        unchecked &= !locked.closed;
        let message = match admitting.and_then(|number| locked.awaited.get_mut(&number)) {
            Some(Awaited {
                presented: presented @ None,
                ..
            }) => {
                *presented = Some(stream);
                return Ok(());
            }
            Some(Awaited {
                presented: Some(_), ..
            }) => {
                "the attestation was presented already, on another connection: expected it once, \
                 as it opens one session"
                    .to_owned()
            }
            // Nothing wakes the wait on a check, so it looks again.
            None if unchecked => {
                drop(locked);
                thread::sleep(POLL);
                continue;
            }
            None => {
                let mut distinct = BTreeSet::new();
                for (number, reason) in reasons {
                    distinct.insert(reason.clone());
                    if let Some(awaited) = locked.awaited.get_mut(&number) {
                        awaited.refused = Some(reason);
                    }
                }
                said_no(&distinct)
            }
        };
        let refused = io::Error::new(io::ErrorKind::InvalidData, message);
        return Err((stream, refused));
    }
}

#[derive(Debug)]
struct Awaiting {
    registry: Arc<Mutex<Registry>>,
    number: u64,
}

impl Pending for Awaiting {
    /// Waits for the connection whose attestation this registration's check admitted, admits it,
    /// and returns it.
    fn connect(self: Box<Self>, wait: Wait<'_>) -> io::Result<Carried> {
        let stream = loop {
            let awaited = "the sandbox's attestation was admitted";
            wait.unstopped(awaited, "the sandbox to present it")?;
            let mut registry = lock(&self.registry);
            let Some(awaited) = registry.awaited.get_mut(&self.number) else {
                unreachable!(
                    "a registration is not awaited while it waits, though it is awaited from its \
                     issue until it takes the connection that its check admitted, here, which \
                     then returns, or drops; and its meeting takes it by value"
                )
            };
            if let Some(stream) = awaited.presented.take() {
                registry.awaited.remove(&self.number);
                break stream;
            }
            if (wait.left)().is_none() {
                let last = match &awaited.refused {
                    Some(reason) => format!(
                        ", and it refused the last attestation that none admitted: {reason}"
                    ),
                    None => String::new(),
                };
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "no attestation that the sandbox's check admits came by the \
                         deadline{last}: expected the sandbox to present it while the deadline \
                         lasts"
                    ),
                ));
            }
            drop(registry);
            // Nothing wakes the wait on a presentation or a stop, so it looks again.
            thread::sleep(POLL);
        };
        let admitted = frame::write(
            &mut Until::new(&stream, wait.deadline()),
            &Admission::Admitted,
            &[],
        );
        admitted
            .and_then(|()| Carried::from(stream).unbounded())
            .map_err(|error| context("the sandbox's attestation can't be admitted", &error))
    }
}

impl Drop for Awaiting {
    fn drop(&mut self) {
        // The registration ends here, unless it took a connection, closing the connection that its
        // check admitted, if any.
        lock(&self.registry).awaited.remove(&self.number);
    }
}
