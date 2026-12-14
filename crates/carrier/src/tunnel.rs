//! A listening sandbox authenticates the gateway by its registration grant.
//! A companion runs its own TLS session inside its sandbox’s relay.

use std::fs::File;
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

pub use handshake::{Action, Event, Handshake};
pub use relay::relay;
use relayed::Within;
use schema::frame;
use schema::sandbox::{
    Admission, Listening, PRESENTATION_TIMEOUT, REGISTRATION_GRANT_BYTES, RegistrationGrant,
    read_grant,
};
use stdx::Deadline;
use stdx::net::Until;

use crate::{Carried, context, tell};

mod handshake;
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

const UNCLAIMED: &str = "no gateway claimed the sandbox by its start's deadline, and the slack \
                         after it: expected the gateway to dial while the start lasts, past which \
                         nothing does, so the sandbox ends";

// Any host behind the gateway's address may reach a listening `sandboxd`, as often as it likes.
// Ten is enough to show why the gateway's own dials failed, which come first unless another peer
// races them, and as many as the kernel's rate limit lets a burst of its messages print
// (`printk_ratelimit_burst`).
const TOLD_PEERS_COUNT: usize = 10;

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
        if by.remaining().is_none() {
            return Err(UNCLAIMED.to_owned());
        }
        let (stream, peer) = match listener.accept() {
            Ok(taken) => taken,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(left) = by.remaining() else {
                    return Err(UNCLAIMED.to_owned());
                };
                stdx::net::wait_readable(listener, left)
                    .map_err(|error| format!("waiting for a connection failed: {error}"))?;
                continue;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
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

fn admitted(
    stream: TcpStream,
    (grant, server): (&RegistrationGrant, Option<&tls::Server>),
    by: Deadline,
) -> Result<Carried, String> {
    (stream.set_nonblocking(false))
        .map_err(|error| format!("making the connection block failed: {error}"))?;
    stdx::net::set_options(&stream)
        .map_err(|error| format!("setting the connection's options failed: {error}"))?;
    let left = by.remaining().unwrap_or_default();
    let until = Deadline::after(left.min(PRESENTATION_TIMEOUT));
    let carried = match server {
        None => Carried::tcp(stream),
        Some(server) => Carried::tls(
            server
                .accept(stream, until)
                .map_err(|error| error.to_string())?,
        ),
    };
    let mut bounded = Until::new(&carried, until);
    let presented = read_grant(&mut bounded).map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => format!(
            "it presented nothing within {} s, or by the sandbox's deadline if sooner: expected \
             the gateway, which presents the sandbox's grant as it connects",
            PRESENTATION_TIMEOUT.as_secs()
        ),
        _ => format!("reading its presentation failed: {error}"),
    })?;
    let Some(presented) = presented else {
        return Err(
            "it closed the connection before it presented a grant: expected the sandbox's"
                .to_owned(),
        );
    };
    if presented != *grant {
        return Err("it presented another registration grant: expected the sandbox's".to_owned());
    }
    frame::write(&mut bounded, &Admission::Admitted, &[])
        .map_err(|error| format!("admitting its grant failed: {error}"))?;
    Ok(carried)
}
