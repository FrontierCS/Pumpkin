//! Parse the HTTP bytes that reached one model client and compare each
//! chunk to the corresponding gateway frame, independent of write sizes.

use std::collections::VecDeque;
use std::io;

use schema::frame;
use sha2::{Digest as _, Sha256};
use ureq_proto::BodyMode;
use ureq_proto::client::state::{RecvBody, RecvResponse};
use ureq_proto::client::{Call, RecvResponseResult, SendRequestResult};
use ureq_proto::http::{Request, StatusCode, header};

use super::{Caller, Model, Socket};

pub(super) struct Expected {
    status: u16,
    chunks: VecDeque<[u8; 32]>,
    cut: Option<bool>,
}

impl Expected {
    pub(super) fn new(status: u16) -> Self {
        Self {
            status,
            chunks: VecDeque::new(),
            cut: None,
        }
    }

    pub(super) fn data(&mut self, body: &[u8]) {
        assert!(self.cut.is_none());
        if !body.is_empty() {
            self.chunks.push_back(Sha256::digest(body).into());
        }
    }

    pub(super) fn end(&mut self, cut: bool) {
        assert!(self.cut.replace(cut).is_none());
    }
}

pub(super) struct Client {
    pub(super) request: u32,
    pub(super) bytes: u64,
    reader: Reader,
    buffer: Vec<u8>,
    hash: Sha256,
}

enum Reader {
    Head(Call<RecvResponse>),
    Body(StatusCode, Call<RecvBody>),
    Bodiless(StatusCode),
    End,
}

pub(super) enum Progress {
    More,
    Head,
    FirstData,
}

impl Client {
    pub(super) fn ask(model: &Model, number: u32) -> io::Result<Socket> {
        let call = &model.request;
        let mut request = Request::builder()
            .method(call.method.as_str())
            .uri(&call.path);
        for (name, value) in &call.headers {
            request = request.header(name, value);
        }
        let request = request
            .header(header::CONTENT_LENGTH, call.body.len())
            .body(())
            .map_err(io::Error::other)?;
        let mut sending = Call::new(request).map_err(io::Error::other)?.proceed();
        let mut head = vec![0; frame::MAX_MESSAGE_BYTES];
        let len = sending.write(&mut head).map_err(io::Error::other)?;
        let receiving = match sending.proceed().map_err(io::Error::other)? {
            Some(SendRequestResult::SendBody(mut body)) => {
                body.consume_direct_write(call.body.len())
                    .map_err(io::Error::other)?;
                body.proceed().ok_or(io::ErrorKind::InvalidData)?
            }
            Some(SendRequestResult::RecvResponse(call)) => call,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        head.truncate(len);
        head.extend_from_slice(&call.body);
        let client = Self {
            request: number,
            bytes: 0,
            reader: Reader::Head(receiving),
            buffer: Vec::new(),
            hash: Sha256::new(),
        };
        Ok(Socket::new(head, Caller::Model(Box::new(client))))
    }

    pub(super) fn receive(
        &mut self,
        bytes: &[u8],
        expected: &mut Expected,
    ) -> io::Result<Progress> {
        self.buffer.extend_from_slice(bytes);
        match std::mem::replace(&mut self.reader, Reader::End) {
            Reader::Head(mut call) => {
                let (used, reply) = call
                    .try_response(&self.buffer, false)
                    .map_err(io::Error::other)?;
                let Some(reply) = reply else {
                    assert_eq!(used, 0);
                    self.reader = Reader::Head(call);
                    return Ok(Progress::More);
                };
                assert_eq!(used, self.buffer.len());
                self.buffer.clear();
                assert!(!reply.headers().contains_key(header::CONTENT_LENGTH));
                assert_eq!(reply.status().as_u16(), expected.status);
                if let RecvResponseResult::RecvBody(mut body) =
                    call.proceed().ok_or(io::ErrorKind::InvalidData)?
                {
                    assert_eq!(body.body_mode(), BodyMode::Chunked);
                    body.stop_on_chunk_boundary(true);
                    self.reader = Reader::Body(reply.status(), body);
                    Ok(Progress::Head)
                } else {
                    assert!(!reply.headers().contains_key(header::TRANSFER_ENCODING));
                    assert_eq!(expected.cut, Some(false));
                    self.reader = Reader::Bodiless(reply.status());
                    Ok(Progress::More)
                }
            }
            Reader::Body(status, mut body) => {
                let mut decoded = vec![0; self.buffer.len()];
                let (used, count) = body
                    .read(&self.buffer, &mut decoded)
                    .map_err(io::Error::other)?;
                self.buffer.drain(..used);
                self.hash.update(&decoded[..count]);
                let first = self.bytes == 0 && count > 0;
                self.bytes += count as u64;
                if used > 0 && body.is_on_chunk_boundary() && !body.can_proceed() {
                    assert_eq!(
                        Some(<[u8; 32]>::from(self.hash.finalize_reset())),
                        expected.chunks.pop_front()
                    );
                }
                self.reader = Reader::Body(status, body);
                Ok(if first {
                    Progress::FirstData
                } else {
                    Progress::More
                })
            }
            Reader::Bodiless(_) | Reader::End => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub(super) fn finish(self, expected: Option<&Expected>, graceful: bool) -> Option<StatusCode> {
        // The gateway can cut before sending any head, for instance when
        // the upstream headers do not fit their encoded frame.
        let Some(expected) = expected else {
            assert!(matches!(self.reader, Reader::Head(_)) && !graceful);
            assert_eq!(self.buffer, b"");
            return None;
        };
        let (status, body) = match self.reader {
            Reader::Body(status, body) => (status, body),
            Reader::Bodiless(status) => {
                assert!(graceful);
                assert_eq!(self.buffer, b"");
                return Some(status);
            }
            Reader::Head(_) | Reader::End => {
                assert!(!graceful);
                return None;
            }
        };
        if graceful {
            assert_eq!(self.buffer, b"");
            assert!(expected.chunks.is_empty());
            assert_eq!(expected.cut, Some(!body.can_proceed()));
        } else {
            assert!(!body.can_proceed());
        }
        body.can_proceed().then_some(status)
    }
}
