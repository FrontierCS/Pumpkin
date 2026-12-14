//! A scripted HTTP peer. The server's response schedule starts when the
//! complete fixed-length request has crossed the simulated socket.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read};
use std::time::Duration;

use sha2::{Digest, Sha256};
use stdx::reactor::Interest;
use ureq_proto::http::uri::PathAndQuery;
use ureq_proto::http::{Method, header};

pub(super) struct Socket {
    pub(super) interest: Option<Interest>,
    request: Request,
    body: Sha256,
    response: VecDeque<(Duration, Vec<u8>)>,
    offset: usize,
}

enum Request {
    Head(Vec<u8>),
    Body(usize),
    Received(Duration),
}

impl Socket {
    pub(super) fn new(response: Vec<(Duration, Vec<u8>)>) -> Self {
        Self {
            interest: Some(Interest::Both),
            request: Request::Head(Vec::new()),
            body: Sha256::new(),
            response: response.into(),
            offset: 0,
        }
    }

    pub(super) fn wake(&self) -> Option<Duration> {
        match self.interest? {
            Interest::Write | Interest::Both => Some(Duration::ZERO),
            Interest::Read => self.read_at(),
        }
    }

    fn read_at(&self) -> Option<Duration> {
        let Request::Received(at) = self.request else {
            return None;
        };
        Some(
            self.response
                .front()
                .map_or(at, |(offset, _)| at.saturating_add(*offset)),
        )
    }

    pub(super) fn read(&mut self, now: Duration, buf: &mut [u8]) -> io::Result<usize> {
        if self.read_at().is_none_or(|at| at > now) || buf.is_empty() {
            return Err(ErrorKind::WouldBlock.into());
        }
        let Some((_, bytes)) = self.response.front() else {
            return Ok(0);
        };
        let count = (&bytes[self.offset..]).read(buf)?;
        self.offset += count;
        if self.offset == bytes.len() {
            self.response.pop_front();
            self.offset = 0;
        }
        Ok(count)
    }

    pub(super) fn write(
        &mut self,
        now: Duration,
        bytes: &[u8],
        expected: &super::Model,
    ) -> io::Result<usize> {
        if bytes.is_empty() {
            return Err(ErrorKind::WouldBlock.into());
        }
        let remaining = match &mut self.request {
            Request::Head(head) => {
                let previous = head.len();
                head.extend_from_slice(bytes);
                if !head[previous.saturating_sub(3)..]
                    .windows(4)
                    .any(|w| w == b"\r\n\r\n")
                {
                    return Ok(bytes.len());
                }
                let (used, request) = ureq_proto::parser::try_parse_request::<128>(head)
                    .map_err(io::Error::other)?
                    .ok_or(ErrorKind::InvalidData)?;
                if request.method() != Method::POST
                    || request.uri().path_and_query().map(PathAndQuery::as_str)
                        != Some(expected.upstream_path.as_str())
                {
                    return Err(ErrorKind::InvalidData.into());
                }
                let size = request
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
                    .ok_or(ErrorKind::InvalidData)?;
                self.body.update(&head[used..]);
                size.checked_sub(head.len() - used)
            }
            Request::Body(remaining) => {
                self.body.update(bytes);
                remaining.checked_sub(bytes.len())
            }
            Request::Received(_) => return Err(ErrorKind::BrokenPipe.into()),
        };
        self.request = match remaining.ok_or(ErrorKind::InvalidData)? {
            0 if self.body.finalize_reset().as_slice() == expected.upstream_body_sha256 => {
                Request::Received(now)
            }
            0 => return Err(ErrorKind::InvalidData.into()),
            left => Request::Body(left),
        };
        Ok(bytes.len())
    }
}
