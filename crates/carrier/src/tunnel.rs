//! The carrier of a container that listens, which the gateway dials through its platform's tunnel.
//!
//! The gateway dials across the Internet, over TLS, at the [`Endpoint`] that the container's create
//! gives ([`Listening`]). It presents the container's [`RegistrationGrant`] as it connects, which
//! tells `sandboxd` that it is the gateway. A companion listens behind its sandbox's relay
//! ([`relay`]), and the gateway reaches it with TLS of the companion's own within the connection to
//! the relay ([`Relayed`]).
//!
//! [`Relayed`]: schema::sandbox::Relayed

use std::fs::File;
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::thread;
use std::time::Duration;

pub use relay::relay;
use relayed::Within;
use schema::frame;
use schema::sandbox::{
    Admission, Endpoint, HELLO_TIMEOUT, Listening, REGISTRATION_GRANT_BYTES, RegistrationGrant,
    read_admission, read_presentation, write_presentation,
};
use stdx::Deadline;
use stdx::net::Until;

use crate::{Carried, POLL, Pending, Polled, Wait, context, tell};

mod relay;
mod relayed;

const RANDOM: &str = "/dev/urandom";

// A dial that fails is tried again after this wait, which doubles up to `REDIAL_MOST`. It starts
// as gRPC's connection backoff does, at its INITIAL_BACKOFF of 1 s:
// https://github.com/grpc/grpc/blob/785ff9afd6410c535a44690e7cca1f81228d8851/doc/connection-backoff.md#L36-L38
// A sandbox's `sandboxd` listens seconds after its create, and the provider's edge may refuse a
// dial until then.
const REDIAL_FIRST: Duration = Duration::from_secs(1);

// Shorter than gRPC's 120 s, as a start's window is minutes, of which a wait spends little.
const REDIAL_MOST: Duration = Duration::from_secs(15);

// A `sandboxd` that listens doesn't block on its listener, so that its deadline is checked between
// polls. A twentieth of a second is a delay that the gateway's dial, taking a round trip or more,
// hardly notices.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

const UNCLAIMED: &str = "no gateway claimed the sandbox by its start's deadline, and the slack \
                         after it: expected the gateway to dial while the start lasts, past which \
                         nothing does, so the sandbox ends";

// Any host behind the gateway's address may reach a listening `sandboxd`, as often as it likes.
// Ten is enough to show why the gateway's own dials failed, which come first unless another peer
// races them, and as many as the kernel's rate limit lets a burst of its messages print
// (`printk_ratelimit_burst`).
const TOLD_PEERS_COUNT: usize = 10;

const LISTENING: &str = "its sandboxd to listen there";

/// Where the gateway dials the sandboxes that listen ([`Listening`]), each at the endpoint its
/// create gives, over TLS with its client, which checks the endpoint's certificate.
///
/// A meeting dials until its deadline, as often as a dial fails, so a slow start, or a slow link,
/// makes it wait, and only the deadline fails it, saying why the last dial failed. TLS that the
/// client refuses, as a certificate it doesn't trust for the endpoint's name, and an answer that
/// refuses the grant, fail it at once.
#[derive(Debug)]
pub struct Dialer {
    client: tls::Client,
}

impl Dialer {
    pub fn new(client: tls::Client) -> Self {
        Self { client }
    }

    /// Issues the grant of one sandbox, in the [`Listening`] that its `sandboxd` is given, and an
    /// [`Unreached`] that takes the sandbox's endpoint, which is known only once the sandbox is
    /// created, and so after the grant is given.
    pub fn issue(&self) -> io::Result<(Listening, Unreached)> {
        let grant = random_grant()?;
        let unreached = Unreached {
            client: self.client.clone(),
            grant: grant.clone(),
            within: None,
        };
        Ok((Listening { grant }, unreached))
    }
}

/// A grant issued for a sandbox, or for a companion, whose endpoint isn't known yet.
#[derive(Debug)]
pub struct Unreached {
    client: tls::Client,
    grant: RegistrationGrant,
    within: Option<Within>,
}

impl Unreached {
    /// The meeting at the endpoint where the sandbox listens. For a companion, that is the endpoint
    /// of its sandbox's relay.
    pub fn at(self, endpoint: Endpoint) -> Box<dyn Pending> {
        let Self {
            client,
            grant,
            within,
        } = self;
        Box::new(Dialed {
            client,
            grant,
            endpoint,
            within,
        })
    }
}

#[derive(Debug)]
struct Dialed {
    client: tls::Client,
    grant: RegistrationGrant,
    endpoint: Endpoint,
    // For a companion, what reaches it within a connection to `endpoint`, its sandbox's relay.
    within: Option<Within>,
}

impl Pending for Dialed {
    fn connect(self: Box<Self>, wait: Wait<'_>) -> io::Result<Carried> {
        let dialed = self.dialed();
        let late = |failed: &dyn std::fmt::Display| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "the gateway didn't reach {dialed} by the deadline: {failed}: expected its \
                     sandboxd to listen there while the deadline lasts"
                ),
            )
        };
        let mut redial = REDIAL_FIRST;
        let mut failed = None;
        loop {
            wait.unstopped(self.awaited(), LISTENING)?;
            let Some(left) = (wait.left)() else {
                return Err(match failed {
                    Some(error) => late(&format_args!("its last dial failed: {error}")),
                    None => late(&"it passed before the first dial"),
                });
            };
            // A dial gets the hello timeout at most, so that one that hangs leaves time for
            // another.
            match self.dial(Deadline::after(left.min(HELLO_TIMEOUT)), wait) {
                Ok(carried) => return Ok(carried),
                Err(DialError::Again(error)) => failed = Some(error),
                Err(DialError::Never(error)) => return Err(error),
            }
            // Waited out in looks, so that a stop is heeded within one, and none outlasts the
            // deadline.
            let until = Deadline::after(redial);
            while until.remaining().is_some() && (wait.left)().is_some() {
                wait.unstopped(self.awaited(), LISTENING)?;
                thread::sleep(POLL);
            }
            redial = (redial * 2).min(REDIAL_MOST);
        }
    }
}

impl Dialed {
    // What the gateway dials, as a message names it.
    fn dialed(&self) -> String {
        match &self.within {
            None => format!("the sandbox at {}", self.endpoint),
            Some(within) => within.dialed(&self.endpoint),
        }
    }

    fn awaited(&self) -> impl std::fmt::Display {
        format!("the gateway reached {}", self.dialed())
    }

    fn dial(&self, by: Deadline, wait: Wait<'_>) -> Result<Carried, DialError> {
        let endpoint = &self.endpoint;
        let stream = self.connect(by, wait)?;
        wait.unstopped(self.awaited(), LISTENING)
            .map_err(DialError::Never)?;
        let secured = match self.client.connect(stream, endpoint.host(), by) {
            Ok(stream) => stream,
            // TLS's own failures are `InvalidData`, a certificate that isn't the endpoint's among
            // them: another dial would meet the same.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                let what =
                    format_args!("the gateway can't trust the sandbox's endpoint {endpoint}");
                return Err(DialError::Never(context(what, &error)));
            }
            Err(error) => return Err(DialError::Again(error)),
        };
        let secured = match &self.within {
            None => secured,
            Some(within) => {
                wait.unstopped(self.awaited(), LISTENING)
                    .map_err(DialError::Never)?;
                // The relay reads `secured`, so nothing of the session goes there: the grant is
                // presented, and the hello said, on the companion's own stream alone.
                within.connect(secured, endpoint, by)?
            }
        };
        let carried = Carried::from(secured);
        self.claim(&carried, by, wait)?;
        carried.unbounded().map_err(|error| {
            DialError::Never(context("the connection's bounds can't be lifted", &error))
        })
    }

    // Presents the grant on `carried`, by `by`, and returns once `sandboxd` admits it. The wait for
    // the admission ends once `wait`'s owner stops it.
    fn claim(&self, carried: &Carried, by: Deadline, wait: Wait<'_>) -> Result<(), DialError> {
        let dialed = self.dialed();
        let presented = write_presentation(&mut Until::new(carried, by), self.grant.bytes());
        presented.map_err(|error| {
            DialError::Again(context(
                format_args!("presenting the grant to {dialed} failed"),
                &error,
            ))
        })?;
        let blocking = |nonblocking| {
            carried.set_nonblocking(nonblocking).map_err(|error| {
                DialError::Never(context("the connection's blocking can't be set", &error))
            })
        };
        blocking(true)?;
        let awaited = self.awaited();
        let mut polled = Polled {
            reader: carried,
            by,
            wait,
            awaited: &awaited,
            expected: LISTENING,
            stop: None,
        };
        let admission = read_admission(&mut polled);
        if let Some(stop) = polled.stop {
            return Err(DialError::Never(stop));
        }
        blocking(false)?;
        match admission {
            Ok(Some(Admission::Admitted)) => Ok(()),
            // A `sandboxd` admits its grant, or closes the connection, telling the peer nothing.
            Ok(Some(Admission::Refused { message })) => Err(DialError::Never(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{dialed} refused the sandbox's grant: {message}: expected a sandboxd, \
                         which admits it"
                ),
            ))),
            // How a `sandboxd` that isn't there yet, behind an edge that took the dial, answers;
            // and how it answers a grant not its own, which only a dial of another sandbox's
            // endpoint presents. A later dial may find it.
            Ok(None) => Err(DialError::Again(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("{dialed} closed the connection before it admitted the grant"),
            ))),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                Err(DialError::Never(context(
                    format_args!("{dialed} answered the grant with no admission"),
                    &error,
                )))
            }
            Err(error) => Err(DialError::Again(context(
                format_args!("reading {dialed}'s admission of the grant failed"),
                &error,
            ))),
        }
    }

    fn connect(&self, by: Deadline, wait: Wait<'_>) -> Result<TcpStream, DialError> {
        let endpoint = &self.endpoint;
        let dialing = format_args!("dialing {endpoint} failed");
        // The resolver's own timeouts and attempts (`resolv.conf(5)`) bound the lookup.
        let addresses = (endpoint.host(), endpoint.port())
            .to_socket_addrs()
            .map_err(|error| DialError::Again(context(dialing, &error)))?;
        let mut failed = io::Error::new(
            io::ErrorKind::NotFound,
            format!("{endpoint} names no address: expected its name to resolve"),
        );
        for address in addresses {
            wait.unstopped(self.awaited(), LISTENING)
                .map_err(DialError::Never)?;
            let Some(left) = by.remaining() else {
                break;
            };
            match TcpStream::connect_timeout(&address, left) {
                Ok(stream) => {
                    stdx::net::set_options(&stream).map_err(|error| {
                        DialError::Never(context(
                            "the connection's TCP options can't be set",
                            &error,
                        ))
                    })?;
                    return Ok(stream);
                }
                Err(error) => failed = context(dialing, &error),
            }
        }
        Err(DialError::Again(failed))
    }
}

// `Again` where a later dial may succeed, as the sandbox may not listen yet; `Never` where it
// can't.
enum DialError {
    Again(io::Error),
    Never(io::Error),
}

fn random_grant() -> io::Result<RegistrationGrant> {
    let mut bytes = [0; REGISTRATION_GRANT_BYTES];
    File::open(RANDOM)
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|error| {
            let what = format_args!(
                "the kernel's random source {RANDOM} can't be read: expected it to give a \
                 registration grant's bytes"
            );
            context(what, &error)
        })?;
    Ok(RegistrationGrant::from(bytes))
}

/// Admits the first peer that presents `grant` on `listener`, by `by`: the sandbox's half.
///
/// `listener` listens at a TCP address of the sandbox's own. It returns the peer's connection. With
/// `server`, each peer's connection runs under its TLS, the grant included.
///
/// Each other peer is told nothing, and its connection closed, with why on standard error, for the
/// first ten of them. Fails once `by` has passed, past which no gateway claims the sandbox.
pub fn listen(
    listener: &TcpListener,
    (grant, server): (&RegistrationGrant, Option<&tls::Server>),
    by: Deadline,
) -> Result<Carried, String> {
    (listener.set_nonblocking(true))
        .map_err(|error| format!("making the listener wait in turns failed: {error}"))?;
    let mut told = 0;
    loop {
        // A peer that the kernel resets before it is taken costs one turn, as any other refusal.
        let (stream, peer) = match listener.accept() {
            Ok(taken) => taken,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if by.remaining().is_none() {
                    return Err(UNCLAIMED.to_owned());
                }
                thread::sleep(ACCEPT_POLL);
                continue;
            }
            Err(error) => return Err(format!("taking a connection failed: {error}")),
        };
        match admitted(stream, (grant, server), by) {
            Ok(carried) => return Ok(carried),
            Err(error) => {
                told += 1;
                if told <= TOLD_PEERS_COUNT {
                    tell(format_args!(
                        "sandboxd: turned away the peer at {peer}: {error}"
                    ));
                }
                if told == TOLD_PEERS_COUNT {
                    tell(format_args!(
                        "sandboxd: telling of no more peers it turns away, having told of \
                         {TOLD_PEERS_COUNT}"
                    ));
                }
            }
        }
    }
}

/// `stream`, under `server`'s TLS if any, once its peer has presented `grant`, which it admits.
/// All of it is done within `HELLO_TIMEOUT` and by `by`.
fn admitted(
    stream: TcpStream,
    (grant, server): (&RegistrationGrant, Option<&tls::Server>),
    by: Deadline,
) -> Result<Carried, String> {
    (stream.set_nonblocking(false))
        .map_err(|error| format!("making the connection block failed: {error}"))?;
    stdx::net::set_options(&stream)
        .map_err(|error| format!("setting the connection's options failed: {error}"))?;
    // No later than `by`, past which no gateway claims the sandbox.
    let left = by.remaining().unwrap_or_default();
    let until = Deadline::after(left.min(HELLO_TIMEOUT));
    let carried = match server {
        None => Carried::from(stream),
        // Nothing is read before the handshake is done, so no grant comes in the clear.
        Some(server) => Carried::from(
            server
                .accept(stream, until)
                .map_err(|error| error.to_string())?,
        ),
    };
    let mut bounded = Until::new(&carried, until);
    let presented = read_presentation(&mut bounded, REGISTRATION_GRANT_BYTES);
    let presented = presented.map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => format!(
            "it presented nothing within {} s, or by the sandbox's deadline if sooner: expected \
             the gateway, which presents the sandbox's grant as it connects",
            HELLO_TIMEOUT.as_secs()
        ),
        _ => format!("reading its presentation failed: {error}"),
    })?;
    let Some(presented) = presented else {
        return Err(
            "it closed the connection before it presented a grant: expected the sandbox's"
                .to_owned(),
        );
    };
    // A presentation of another length is no grant's, and so not the sandbox's.
    let presented = <[u8; REGISTRATION_GRANT_BYTES]>::try_from(presented.as_slice());
    if !presented.is_ok_and(|bytes| RegistrationGrant::from(bytes) == *grant) {
        return Err("it presented another registration grant: expected the sandbox's".to_owned());
    }
    frame::write(&mut bounded, &Admission::Admitted, &[])
        .map_err(|error| format!("admitting its grant failed: {error}"))?;
    (carried.unbounded())
        .map_err(|error| format!("lifting the bounds on the connection failed: {error}"))
}
