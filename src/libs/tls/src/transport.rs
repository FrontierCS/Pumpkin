use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::rc::Rc;

use rustls::ClientConnection;
use rustls::pki_types::ServerName;
use stdx::net::Socket as _;
use stdx::reactor::Interest;

use super::{CHUNK_BYTES, Client, tls};

/// TCP, optionally secured with TLS, driven by one thread on socket readiness.
pub struct Transport {
    socket: Rc<TcpStream>,
    phase: Phase,
    tls: Option<Box<Session>>,
}

struct Session {
    active: ClientConnection,
    outer: Option<Box<ClientConnection>>,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Connecting,
    Handshaking,
    Open,
}

impl Transport {
    /// Start connecting to a resolved address. Authenticate the peer against
    /// the supplied DNS name or IP address, independently of the dialed address.
    pub fn connect(address: SocketAddr, secure: Option<(&Client, &str)>) -> io::Result<Self> {
        let tls = match secure {
            None => None,
            Some((client, name)) => Some(Box::new(Session {
                active: connection(client, name)?,
                outer: None,
            })),
        };
        let socket = stdx::net::connect(address)?;
        socket.set_nodelay(true)?;
        Ok(Self {
            socket: Rc::new(socket),
            phase: Phase::Connecting,
            tls,
        })
    }

    #[cfg(test)]
    /// Start another handshake within an open TLS connection. Bytes already
    /// accepted by the outer connection precede the handshake. Further writes
    /// wait for [`advance`](Self::advance) to authenticate the inner peer.
    fn secure(&mut self, client: &Client, name: &str) -> io::Result<()> {
        let Some(session) = &mut self.tls else {
            return Err(ErrorKind::InvalidInput.into());
        };
        if self.phase != Phase::Open || session.outer.is_some() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let outer = std::mem::replace(&mut session.active, connection(client, name)?);
        session.outer = Some(Box::new(outer));
        self.phase = Phase::Handshaking;
        Ok(())
    }

    /// Register this handle for readiness. Remove the registration when
    /// dropping the transport so it does not keep the connection open.
    pub fn socket(&self) -> Rc<TcpStream> {
        self.socket.clone()
    }

    /// Drive the connection, handshake and pending writes. True once plaintext
    /// I/O may start. Keep calling on readiness until the exchange ends.
    pub fn advance(&mut self) -> io::Result<bool> {
        if self.phase == Phase::Connecting {
            if let Some(error) = self.socket.take_error()? {
                return Err(error);
            }
            match self.socket.peer_addr() {
                Ok(_) => {
                    self.phase = if self.tls.is_some() {
                        Phase::Handshaking
                    } else {
                        Phase::Open
                    };
                }
                Err(error) if error.kind() == ErrorKind::NotConnected => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        let Some(session) = &mut self.tls else {
            return Ok(true);
        };
        if session.wants_write()
            && let Err(error) = session.send(&self.socket)
            && !pending(&error)
        {
            return Err(error);
        }
        if session.active.is_handshaking() && session.active.wants_read() {
            match session.receive(&self.socket) {
                Ok(()) => {}
                Err(error) if pending(&error) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        // rustls can finish verification before its last handshake flight is sent.
        if !session.active.is_handshaking() && !session.wants_write() {
            self.phase = Phase::Open;
        }
        Ok(self.phase == Phase::Open)
    }

    /// Socket readiness for the next turn, including pending TLS records.
    pub fn interest(&self, requested: Interest) -> Interest {
        if self.phase == Phase::Connecting {
            return Interest::Write;
        }
        let Some(session) = &self.tls else {
            return requested;
        };
        if self.phase == Phase::Handshaking {
            return if session.wants_write() {
                Interest::Write
            } else {
                Interest::Read
            };
        }
        if session.wants_write() && requested == Interest::Read {
            Interest::Both
        } else {
            requested
        }
    }

    /// A read can consume buffered records or a clean close without waiting
    /// for the socket. Check this before suspending a partially drained reader.
    pub fn readable(&self) -> bool {
        self.phase == Phase::Open
            && self.tls.as_ref().is_some_and(|session| {
                !session.active.wants_read()
                    || session
                        .outer
                        .as_ref()
                        .is_some_and(|outer| !outer.wants_read())
            })
    }

    pub fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.phase != Phase::Open {
            return Err(ErrorKind::WouldBlock.into());
        }
        let Some(session) = &mut self.tls else {
            return self.socket.try_read(bytes);
        };
        if !bytes.is_empty() && session.active.wants_read() {
            session.receive(&self.socket)?;
        }
        session.active.reader().read(bytes)
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.phase != Phase::Open {
            return Err(ErrorKind::WouldBlock.into());
        }
        let Some(session) = &mut self.tls else {
            return self.socket.try_write(bytes);
        };
        // Hand at most one record to rustls. No further plaintext is accepted
        // until the socket has taken that record.
        if session.wants_write() {
            return Err(ErrorKind::WouldBlock.into());
        }
        session
            .active
            .writer()
            .write(&bytes[..bytes.len().min(CHUNK_BYTES)])
    }
}

impl Session {
    fn wants_write(&self) -> bool {
        self.active.wants_write() || self.outer.as_ref().is_some_and(|outer| outer.wants_write())
    }

    fn send(&mut self, mut socket: &TcpStream) -> io::Result<()> {
        let Some(outer) = &mut self.outer else {
            return send(&mut self.active, &mut socket);
        };
        if !outer.wants_write() {
            send(&mut self.active, &mut outer.writer())?;
        }
        send(outer, &mut socket)
    }

    fn receive(&mut self, mut socket: &TcpStream) -> io::Result<()> {
        let Some(outer) = &mut self.outer else {
            return receive(&mut self.active, &mut socket);
        };
        if outer.wants_read() {
            receive(outer, &mut socket)?;
        }
        // An inner handshake can span several reads of one outer record.
        // No further socket event is needed to finish that record.
        while self.active.wants_read() && !outer.wants_read() {
            receive(&mut self.active, &mut outer.reader())?;
        }
        Ok(())
    }
}

fn connection(client: &Client, name: &str) -> io::Result<ClientConnection> {
    let server = ServerName::try_from(name.to_owned())
        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
    client.connection(server)
}

fn send(session: &mut ClientConnection, wire: &mut dyn Write) -> io::Result<()> {
    if session.write_tls(wire)? == 0 {
        return Err(ErrorKind::WriteZero.into());
    }
    Ok(())
}

fn receive(session: &mut ClientConnection, wire: &mut dyn Read) -> io::Result<()> {
    if session.read_tls(wire)? == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    let state = session.process_new_packets().map_err(|error| tls(&error))?;
    if session.is_handshaking() && state.peer_has_closed() {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn pending(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

#[cfg(test)]
mod tests;
