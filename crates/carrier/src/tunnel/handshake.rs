//! A reverse connection starts at the platform endpoint. A relay can see its
//! route but the grant must travel inside the companion's authenticated stream.

use std::io::{self, ErrorKind};
use std::time::Duration;

use schema::frame::Decoder;
use schema::sandbox::{
    Admission, Endpoint, PRESENTATION_TIMEOUT, Presented, admission_decoder, route,
    write_presentation,
};

use super::{DialError, REDIAL_FIRST, REDIAL_MOST, Unreached};
use crate::context;

pub enum Event<'a, 'b> {
    /// Start, wake for a timer, or inspect the outstanding action.
    Poll,
    /// The requested TLS handshake has verified its peer.
    Secured,
    Written(usize),
    /// Supply plaintext. An empty slice means EOF. The first bytes of the
    /// session may follow admission in the same read and remain in the slice.
    Received(&'a mut &'b [u8]),
    Failed(io::Error),
    Stopped,
}

pub enum Action<'a> {
    /// Dial the endpoint and verify its host name with this client by `by`.
    Connect {
        endpoint: &'a Endpoint,
        client: &'a tls::Client,
        by: Duration,
    },
    Write(&'a [u8]),
    /// Authenticate the companion over the existing connection to the relay.
    Secure {
        client: &'a tls::Client,
        name: &'a str,
    },
    Read,
    /// Discard this connection. Poll at `at` to start a fresh attempt.
    Retry {
        at: Duration,
    },
    Admitted,
}

pub struct Handshake {
    target: Unreached,
    endpoint: Endpoint,
    by: Duration,
    deadline: Duration,
    delay: Duration,
    phase: Phase,
}

enum Phase {
    New,
    Connecting,
    Routing(Output),
    Securing,
    Presenting(Output),
    Answer(Decoder<Admission>),
    Retry(io::Error),
    Admitted,
    Failed,
}

struct Output {
    bytes: Vec<u8>,
    sent: usize,
}

impl Output {
    fn remaining(&self) -> &[u8] {
        &self.bytes[self.sent..]
    }

    fn written(&mut self, n: usize) -> Result<bool, DialError> {
        if n > self.remaining().len() {
            return Err(invalid("the write exceeded the pending handshake bytes"));
        }
        self.sent += n;
        Ok(self.sent == self.bytes.len())
    }
}

impl Unreached {
    /// The startup deadline covers all dials, TLS handshakes and admission.
    pub fn begin(self, endpoint: Endpoint, by: Duration) -> Handshake {
        Handshake {
            target: self,
            endpoint,
            by,
            deadline: by,
            delay: REDIAL_FIRST,
            phase: Phase::New,
        }
    }
}

impl Handshake {
    /// The next timer on the same monotonic clock as [`Self::step`].
    pub fn deadline(&self) -> Duration {
        self.deadline
    }

    /// Report one event for the outstanding action. After admission or an
    /// error the handshake is finished.
    pub fn step(&mut self, now: Duration, event: Event<'_, '_>) -> io::Result<Action<'_>> {
        match self.advance(now, event) {
            Ok(()) => {}
            Err(DialError::Again(error)) => {
                self.deadline = self.by.min(now.saturating_add(self.delay));
                self.delay = (self.delay * 2).min(REDIAL_MOST);
                self.phase = Phase::Retry(error);
            }
            Err(DialError::Never(error)) => {
                self.phase = Phase::Failed;
                return Err(error);
            }
        }
        Ok(match &self.phase {
            Phase::Connecting => Action::Connect {
                endpoint: &self.endpoint,
                client: &self.target.client,
                by: self.deadline,
            },
            Phase::Routing(output) | Phase::Presenting(output) => Action::Write(output.remaining()),
            Phase::Securing => {
                let Some(peer) = &self.target.within else {
                    unreachable!("only a companion route starts nested TLS")
                };
                Action::Secure {
                    client: &peer.client,
                    name: peer.companion.as_str(),
                }
            }
            Phase::Answer(_) => Action::Read,
            Phase::Retry(_) => Action::Retry { at: self.deadline },
            Phase::Admitted => Action::Admitted,
            Phase::New | Phase::Failed => unreachable!("a valid event starts or advances a dial"),
        })
    }

    fn advance(&mut self, now: Duration, event: Event<'_, '_>) -> Result<(), DialError> {
        if matches!(self.phase, Phase::Failed | Phase::Admitted) {
            return Err(invalid("the handshake is already finished"));
        }
        if matches!(event, Event::Stopped) {
            return Err(DialError::Never(io::Error::other(format!(
                "the meeting stopped before the gateway reached {}",
                self.dialed()
            ))));
        }
        if now >= self.by {
            let timeout = io::Error::from(ErrorKind::TimedOut);
            let error = match &self.phase {
                Phase::New => None,
                Phase::Retry(last) => Some(last),
                _ => Some(&timeout),
            };
            return Err(DialError::Never(self.late(error)));
        }
        if matches!(self.phase, Phase::New | Phase::Retry(_)) {
            if !matches!(event, Event::Poll) {
                return Err(invalid("no active connection for this handshake event"));
            }
            if matches!(self.phase, Phase::New) || now >= self.deadline {
                self.deadline = self.by.min(now.saturating_add(PRESENTATION_TIMEOUT));
                self.phase = Phase::Connecting;
            }
            return Ok(());
        }
        if now >= self.deadline {
            return Err(DialError::Again(ErrorKind::TimedOut.into()));
        }
        self.exchange(event)
    }

    fn exchange(&mut self, event: Event<'_, '_>) -> Result<(), DialError> {
        match (&mut self.phase, event) {
            (_, Event::Poll) => {}
            (_, Event::Failed(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            (_, Event::Failed(error)) => return self.failed(error),
            (Phase::Connecting, Event::Secured) => {
                self.phase = if let Some(peer) = &self.target.within {
                    Phase::Routing(Output {
                        bytes: route(&peer.companion).into_bytes(),
                        sent: 0,
                    })
                } else {
                    self.present()?
                };
            }
            (Phase::Routing(_) | Phase::Presenting(_), Event::Written(0)) => {
                return self.failed(ErrorKind::WriteZero.into());
            }
            (Phase::Routing(output), Event::Written(n)) => {
                if output.written(n)? {
                    self.phase = Phase::Securing;
                }
            }
            (Phase::Securing, Event::Secured) => self.phase = self.present()?,
            (Phase::Presenting(output), Event::Written(n)) => {
                if output.written(n)? {
                    self.phase = Phase::Answer(admission_decoder());
                }
            }
            (Phase::Answer(decoder), Event::Received(bytes)) => {
                let answer = if bytes.is_empty() {
                    decoder.eof().map(|()| None)
                } else {
                    match decoder.push(bytes) {
                        Ok(None) => return Ok(()),
                        result => result.map(|frame| frame.map(|(answer, _)| answer)),
                    }
                };
                self.admission(answer)?;
                self.phase = Phase::Admitted;
            }
            _ => {
                return Err(invalid(
                    "the event did not answer the outstanding handshake action",
                ));
            }
        }
        Ok(())
    }

    fn present(&self) -> Result<Phase, DialError> {
        let mut bytes = Vec::new();
        write_presentation(&mut bytes, Presented::Grant(&self.target.grant))
            .map_err(DialError::Never)?;
        Ok(Phase::Presenting(Output { bytes, sent: 0 }))
    }

    fn failed(&self, error: io::Error) -> Result<(), DialError> {
        Err(match (&self.phase, &self.target.within) {
            (Phase::Connecting, _) if error.kind() == ErrorKind::InvalidData => {
                let endpoint = &self.endpoint;
                let what =
                    format_args!("the gateway can't trust the sandbox's endpoint {endpoint}");
                DialError::Never(context(what, &error))
            }
            (Phase::Connecting, _) => DialError::Again(error),
            (Phase::Routing(_) | Phase::Securing, Some(peer)) => {
                peer.failed(&self.endpoint, &error)
            }
            (Phase::Presenting(_), _) => DialError::Again(context(
                format_args!("presenting the grant to {} failed", self.dialed()),
                &error,
            )),
            (Phase::Answer(_), _) => return self.admission(Err(error)),
            _ => invalid("no active connection to fail"),
        })
    }

    fn late(&self, failed: Option<&io::Error>) -> io::Error {
        let dialed = self.dialed();
        let why = match failed {
            Some(error) => format!("its last dial failed: {error}"),
            None => "it passed before the first dial".to_owned(),
        };
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the gateway didn't reach {dialed} by the deadline: {why}: expected its \
                 sandboxd to listen there while the deadline lasts"
            ),
        )
    }

    fn dialed(&self) -> String {
        match &self.target.within {
            None => format!("the sandbox at {}", self.endpoint),
            Some(within) => within.dialed(&self.endpoint),
        }
    }

    fn admission(&self, admission: io::Result<Option<Admission>>) -> Result<(), DialError> {
        let dialed = self.dialed();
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
}

fn invalid(message: &'static str) -> DialError {
    DialError::Never(io::Error::new(ErrorKind::InvalidInput, message))
}
