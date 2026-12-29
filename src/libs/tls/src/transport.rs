use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::rc::Rc;

use rustls::ClientConnection;
use rustls::pki_types::ServerName;
use stdx::net::Socket as _;
use stdx::reactor::Interest;

use super::{Client, tls};

/// A TLS record's most plaintext.
const CHUNK_BYTES: usize = 16 * 1024;

/// TCP, optionally secured with TLS, driven by one thread on socket readiness.
pub struct Transport {
    socket: Rc<TcpStream>,
    phase: Phase,
    tls: Option<Box<ClientConnection>>,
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
            Some((client, name)) => {
                let server = ServerName::try_from(name.to_owned())
                    .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
                Some(Box::new(client.connection(server)?))
            }
        };
        let socket = stdx::net::connect(address)?;
        socket.set_nodelay(true)?;
        Ok(Self {
            socket: Rc::new(socket),
            phase: Phase::Connecting,
            tls,
        })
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
            && let Err(error) = send(session, &self.socket)
            && !pending(&error)
        {
            return Err(error);
        }
        if session.is_handshaking() && session.wants_read() {
            match receive(session, &self.socket) {
                Ok(()) => {}
                Err(error) if pending(&error) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        // rustls can finish verification before its last handshake flight is sent.
        if !session.is_handshaking() && !session.wants_write() {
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
            && self
                .tls
                .as_ref()
                .is_some_and(|session| !session.wants_read())
    }

    pub fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.phase != Phase::Open {
            return Err(ErrorKind::WouldBlock.into());
        }
        let Some(session) = &mut self.tls else {
            return self.socket.try_read(bytes);
        };
        if !bytes.is_empty() && session.wants_read() {
            receive(session, &self.socket)?;
        }
        session.reader().read(bytes)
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
            .writer()
            .write(&bytes[..bytes.len().min(CHUNK_BYTES)])
    }
}

fn send(session: &mut ClientConnection, mut socket: &TcpStream) -> io::Result<()> {
    if session.write_tls(&mut socket)? == 0 {
        return Err(ErrorKind::WriteZero.into());
    }
    Ok(())
}

fn receive(session: &mut ClientConnection, mut socket: &TcpStream) -> io::Result<()> {
    if session.read_tls(&mut socket)? == 0 {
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
