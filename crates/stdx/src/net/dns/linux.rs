use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsFd, BorrowedFd};

use rustix::rand::{GetRandomFlags, getrandom};

use super::Questions;
use crate::reactor::Interest;

pub(super) fn ids() -> io::Result<[u16; 2]> {
    let mut bytes = [0; 4];
    if getrandom(&mut bytes, GetRandomFlags::NONBLOCK)? != bytes.len() {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    let [a, b, c, d] = bytes;
    let first = u16::from_be_bytes([a, b]);
    let second = u16::from_be_bytes([c, d]);
    Ok([first, if second == first { !first } else { second }])
}

pub(super) struct Transport {
    socket: Socket,
    sent: usize,
    buffer: Vec<u8>,
    offset: usize,
}

enum Socket {
    Datagram(UdpSocket),
    Stream(TcpStream),
}

impl AsFd for Transport {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match &self.socket {
            Socket::Datagram(socket) => socket.as_fd(),
            Socket::Stream(stream) => stream.as_fd(),
        }
    }
}

impl Transport {
    pub(super) fn udp(server: SocketAddr) -> io::Result<Self> {
        let socket = if server.is_ipv4() {
            UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?
        } else {
            UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))?
        };
        socket.set_nonblocking(true)?;
        // The kernel filters datagrams by both nameserver IP and port.
        socket.connect(server)?;
        Ok(Self {
            socket: Socket::Datagram(socket),
            sent: 0,
            // No EDNS. Reserve one extra byte to detect an oversized datagram.
            buffer: vec![0; 513],
            offset: 0,
        })
    }

    pub(super) fn tcp(&self) -> io::Result<Self> {
        let Socket::Datagram(udp) = &self.socket else {
            return Err(ErrorKind::InvalidData.into());
        };
        let stream = crate::net::connect(udp.peer_addr()?)?;
        Ok(Self {
            socket: Socket::Stream(stream),
            sent: 0,
            buffer: vec![0; 2],
            offset: 0,
        })
    }

    pub(super) fn interest(&self) -> Interest {
        if self.sent < 2 {
            Interest::Write
        } else {
            Interest::Read
        }
    }

    pub(super) fn exchange(&mut self, questions: &Questions) -> io::Result<Option<&[u8]>> {
        if let Some(packet) = questions.requests.get(self.sent) {
            match &mut self.socket {
                Socket::Datagram(socket) => {
                    if socket.send(&packet[2..])? != packet.len() - 2 {
                        return Err(ErrorKind::WriteZero.into());
                    }
                }
                Socket::Stream(stream) => {
                    if let Some(error) = stream.take_error()? {
                        return Err(error);
                    }
                    let n = stream.write(&packet[self.offset..])?;
                    if n == 0 {
                        return Err(ErrorKind::WriteZero.into());
                    }
                    self.offset += n;
                    if self.offset < packet.len() {
                        return Ok(None);
                    }
                    self.offset = 0;
                }
            }
            self.sent += 1;
            return Ok(None);
        }
        match &mut self.socket {
            Socket::Datagram(socket) => {
                let n = socket.recv(&mut self.buffer)?;
                Ok((n < self.buffer.len()).then_some(&self.buffer[..n]))
            }
            Socket::Stream(stream) => {
                if self.offset == 0 {
                    self.buffer.truncate(2);
                }
                let n = stream.read(&mut self.buffer[self.offset..])?;
                if n == 0 {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                self.offset += n;
                if self.offset < self.buffer.len() {
                    return Ok(None);
                }
                if self.buffer.len() == 2 {
                    let len = u16::from_be_bytes([self.buffer[0], self.buffer[1]]);
                    if len == 0 {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    self.buffer.resize(usize::from(len) + 2, 0);
                    return Ok(None);
                }
                self.offset = 0;
                Ok(Some(&self.buffer[2..]))
            }
        }
    }
}
