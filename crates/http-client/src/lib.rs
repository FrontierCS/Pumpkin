//! One HTTP/1.1 exchange. The caller owns the connection.

use std::io::{self, ErrorKind};
use std::mem;

use http::{Method, Request, Response, StatusCode, Version, header};
use ureq_proto::client::state::{RecvBody, RecvResponse};
use ureq_proto::client::{Await100Result, Call, RecvResponseResult, SendRequestResult};
pub use ureq_proto::http;
use ureq_proto::{BodyMode, Error};

mod location;
pub use location::redirect;

pub mod live;

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_REQUEST_HEAD_BYTES: usize = 128 * 1024;
// Bound each turn even during a large upload.
const TRANSFER_BYTES: usize = 16 * 1024;

pub struct Exchange {
    phase: Phase,
    input: Vec<u8>,
    decoded: Vec<u8>,
    consumed: usize,
    scanned: usize,
    eof: bool,
}

enum Phase {
    Head {
        call: Call<RecvResponse>,
        upload: Upload,
    },
    Body(Call<RecvBody>),
    Complete,
}

struct Upload {
    current: Vec<u8>,
    next: Vec<u8>,
    sent: usize,
}

pub enum Step<'a> {
    /// Send a prefix, then report its length with [`Exchange::written`].
    Write(&'a [u8]),
    /// Read at most this many bytes, then call [`Exchange::received`].
    Read(usize),
    /// The final response, including redirects and errors.
    Head(Response<()>),
    /// The next nonempty part of the decoded body.
    Data(&'a [u8]),
    Complete,
}

// An invalid explicit port also yields None. Only a bare host can use the default.
fn authority(uri: &http::Uri) -> bool {
    let Some(a) = uri.authority() else {
        return false;
    };
    let host = a.host();
    if host.is_empty() || a.as_str().contains('@') {
        return false;
    }
    if let Some(literal) = host.strip_prefix('[')
        && literal
            .strip_suffix(']')
            .is_none_or(|ip| ip.parse::<std::net::Ipv6Addr>().is_err())
    {
        return false;
    }
    match a.as_str().strip_prefix(host) {
        Some("") => true,
        Some(suffix) => suffix.strip_prefix(':').is_some_and(|port| {
            port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
        }),
        None => false,
    }
}

impl Exchange {
    /// Frames a POST or a bodyless GET or PUT to an absolute URL.
    pub fn new(request: Request<Vec<u8>>) -> io::Result<Self> {
        let (mut parts, body) = request.into_parts();
        let length = match parts.method {
            Method::POST => Some(body.len()),
            Method::PUT if body.is_empty() => Some(0),
            Method::GET if body.is_empty() => None,
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        if parts.version != Version::HTTP_11
            || !matches!(parts.uri.scheme_str(), Some("http" | "https"))
            || !authority(&parts.uri)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        for name in [
            header::HOST,
            header::TRANSFER_ENCODING,
            header::CONTENT_LENGTH,
            header::CONNECTION,
            header::ACCEPT_ENCODING,
        ] {
            parts.headers.remove(name);
        }
        let mut call = Call::new(Request::from_parts(parts, ())).map_err(invalid)?;
        call.header(header::ACCEPT_ENCODING, "identity")
            .map_err(invalid)?;
        if let Some(length) = length {
            call.header(header::CONTENT_LENGTH, length)
                .map_err(invalid)?;
        }
        call.header(header::CONNECTION, "close").map_err(invalid)?;
        for (name, value) in [(header::USER_AGENT, "pumpkin"), (header::ACCEPT, "*/*")] {
            if !call.headers().contains_key(&name) {
                call.header(name, value).map_err(invalid)?;
            }
        }
        let mut call = call.proceed();
        let mut head = vec![0; MAX_REQUEST_HEAD_BYTES];
        let len = call.write(&mut head).map_err(invalid)?;
        head.truncate(len);
        // The fixed-length body is already in wire form. Keep it for short writes while
        // allowing the peer to answer before it has accepted the entire upload.
        let send = match call.proceed().map_err(invalid)? {
            Some(SendRequestResult::SendBody(call)) => Await100Result::SendBody(call),
            Some(SendRequestResult::RecvResponse(call)) => Await100Result::RecvResponse(call),
            Some(SendRequestResult::Await100(call)) => call.proceed().map_err(invalid)?,
            None => return Err(invalid(Error::OutputOverflow)),
        };
        let call = match send {
            Await100Result::RecvResponse(call) => call,
            Await100Result::SendBody(mut call) => {
                call.consume_direct_write(body.len()).map_err(invalid)?;
                call.proceed().ok_or(ErrorKind::InvalidInput)?
            }
        };
        let upload = Upload {
            current: head,
            next: body,
            sent: 0,
        };
        Ok(Self {
            phase: Phase::Head { call, upload },
            input: Vec::new(),
            decoded: Vec::new(),
            consumed: 0,
            scanned: 0,
            eof: false,
        })
    }

    /// Report a short or complete write of the most recent [`Step::Write`].
    ///
    /// # Panics
    /// Panics if the reported write exceeds the pending bytes or follows a final response.
    #[expect(
        clippy::missing_assert_message,
        reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
                  xtask/tests/it/tidy_repository/exempt.rs lists"
    )]
    pub fn written(&mut self, count: usize) {
        let Phase::Head { upload, .. } = &mut self.phase else {
            unreachable!("the final response ends the upload")
        };
        assert!(count <= upload.pending().len());
        upload.sent += count;
        if upload.sent == upload.current.len() {
            upload.current = mem::take(&mut upload.next);
            upload.sent = 0;
        }
    }

    /// The peer may also send an early response during [`Step::Write`].
    pub fn read_limit(&self) -> usize {
        self.room()
    }

    fn room(&self) -> usize {
        (MAX_HEAD_BYTES - (self.input.len() - self.consumed)).min(TRANSFER_BYTES)
    }

    /// Supply at most [`Self::read_limit`] bytes. An empty slice signals EOF.
    ///
    /// # Panics
    /// Panics on input after EOF or in excess of the read limit.
    #[expect(
        clippy::missing_assert_message,
        reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
                  xtask/tests/it/tidy_repository/exempt.rs lists"
    )]
    pub fn received(&mut self, bytes: &[u8]) {
        assert!(!self.eof && bytes.len() <= self.room());
        self.eof = bytes.is_empty();
        self.input.drain(..self.consumed);
        self.consumed = 0;
        self.input.extend_from_slice(bytes);
    }

    /// Each head or body part is returned once. Stop stepping on completion or error.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
                  xtask/tests/it/tidy_repository/exempt.rs lists"
    )]
    pub fn step(&mut self) -> io::Result<Step<'_>> {
        match &mut self.phase {
            Phase::Head { call, .. } => loop {
                let input = &self.input[self.consumed..];
                // Avoid reparsing the whole head for each byte of a fragmented response.
                let start = self.scanned.saturating_sub(3);
                let Some(end) = input[start..].windows(4).position(|w| w == b"\r\n\r\n") else {
                    self.scanned = input.len();
                    break;
                };
                let input = &input[..start + end + 4];
                let (used, head) = call.try_response(input, false).map_err(invalid)?;
                if used != input.len() {
                    return Err(ErrorKind::InvalidData.into());
                }
                self.consumed += used;
                self.scanned = 0;
                if let Some(head) = head {
                    check_framing(&head)?;
                    self.finish_head()?;
                    return Ok(Step::Head(head));
                }
            },
            Phase::Body(call) => loop {
                let done = match call.body_mode() {
                    BodyMode::CloseDelimited => self.eof && self.consumed == self.input.len(),
                    _ => call.can_proceed(),
                };
                if done {
                    return Ok(Step::Complete);
                }
                let input = &self.input[self.consumed..];
                // Only an incomplete chunk size, delimiter or trailer can stall the decoder
                // on nonempty input. Retry once the line ends, even if it spans many reads.
                if self.scanned > 0 && !input[self.scanned..].contains(&b'\n') {
                    self.scanned = input.len();
                    break;
                }
                let (used, written) = call.read(input, &mut self.decoded).map_err(invalid)?;
                if used == 0 {
                    if input.contains(&b'\n') {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    self.scanned = input.len();
                    break;
                }
                self.scanned = 0;
                self.consumed += used;
                if written > 0 {
                    return Ok(Step::Data(&self.decoded[..written]));
                }
            },
            Phase::Complete => return Ok(Step::Complete),
        }
        if self.eof {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let room = self.room();
        if room == 0 {
            return Err(ErrorKind::InvalidData.into());
        }
        if let Phase::Head { upload, .. } = &self.phase
            && !upload.current.is_empty()
        {
            return Ok(Step::Write(upload.pending()));
        }
        Ok(Step::Read(room))
    }

    fn finish_head(&mut self) -> io::Result<()> {
        let Phase::Head { call, .. } = mem::replace(&mut self.phase, Phase::Complete) else {
            unreachable!("only the head decoder accepts a response")
        };
        if let RecvResponseResult::RecvBody(mut call) =
            call.proceed().ok_or(ErrorKind::InvalidData)?
        {
            // A bad next chunk must not discard bytes from a good one in the same read.
            call.stop_on_chunk_boundary(true);
            self.phase = Phase::Body(call);
            self.decoded.resize(TRANSFER_BYTES, 0);
        }
        Ok(())
    }
}

impl Upload {
    fn pending(&self) -> &[u8] {
        let bytes = &self.current[self.sent..];
        &bytes[..bytes.len().min(TRANSFER_BYTES)]
    }
}

fn invalid(error: Error) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, error)
}

fn check_framing(head: &Response<()>) -> io::Result<()> {
    if head.status() == StatusCode::SWITCHING_PROTOCOLS {
        return Err(ErrorKind::InvalidData.into());
    }
    // The client decodes only a single chunked transfer coding.
    let mut encodings = head.headers().get_all(header::TRANSFER_ENCODING).iter();
    if let Some(value) = encodings.next()
        && (!value.as_bytes().eq_ignore_ascii_case(b"chunked")
            || encodings.next().is_some()
            || head.headers().contains_key(header::CONTENT_LENGTH)
            || head.version() != Version::HTTP_11)
    {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}
