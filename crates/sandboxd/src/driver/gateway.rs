//! Rotate uploads and collections at frame boundaries. The frame being
//! written cannot be preempted, even if its caller has left.

use std::collections::VecDeque;
use std::io::{self, Cursor, Read};

use schema::frame;
use schema::sandbox::FromSandbox;
use stdx::reactor::Interest;

use super::{Collected, Frames, Io, Pending, Source, blocked};

#[derive(Default)]
pub(super) struct Output {
    sending: Option<Pending>,
    queued: VecDeque<Send>,
    armed: bool,
}

enum Send {
    Frame(Vec<u8>),
    Upload {
        message: FromSandbox,
        body: io::Take<Cursor<Vec<u8>>>,
    },
    Collection(u32, Frames),
}

impl Output {
    pub(super) fn send(&mut self, message: &FromSandbox) -> io::Result<()> {
        self.queued
            .push_back(Send::Frame(frame::encode(message, &[])?));
        Ok(())
    }

    pub(super) fn reply(&mut self, stream: u32, result: Result<(), String>) -> io::Result<()> {
        self.send(&match result {
            Ok(()) => FromSandbox::Done { stream },
            Err(message) => FromSandbox::Failed { stream, message },
        })
    }

    pub(super) fn collect(&mut self, stream: u32, frames: Frames) {
        self.queued.push_back(Send::Collection(stream, frames));
    }

    pub(super) fn cancel_collect(&mut self, stream: u32) {
        self.queued
            .retain(|item| !matches!(item, Send::Collection(id, _) if *id == stream));
    }

    pub(super) fn upload(&mut self, message: FromSandbox, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let len = bytes.len() as u64;
            self.queued.push_back(Send::Upload {
                message,
                body: Cursor::new(bytes).take(len),
            });
        }
    }

    pub(super) fn idle(&self) -> bool {
        self.sending.is_none()
    }

    pub(super) fn arm(&mut self, io: &mut impl Io, call: bool) -> io::Result<()> {
        let writable = self.sending.is_some() || !self.queued.is_empty() || call;
        if writable != self.armed {
            io.interest(
                Source::Gateway,
                Some(if writable {
                    Interest::Both
                } else {
                    Interest::Read
                }),
            )?;
            self.armed = writable;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, io: &mut impl Io) -> io::Result<()> {
        if self.sending.is_none() {
            self.sending = self.next()?.map(Pending::new);
        }
        if let Some(frame) = &mut self.sending {
            match frame.write(io, Source::Gateway) {
                Ok(()) if frame.done() => self.sending = None,
                Ok(()) => {}
                Err(error) if blocked(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn started(&mut self, frame: Pending) {
        if !frame.done() {
            assert!(self.sending.replace(frame).is_none());
        }
    }

    fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        let Some(item) = self.queued.pop_front() else {
            return Ok(None);
        };
        Ok(Some(match item {
            Send::Frame(bytes) => bytes,
            Send::Upload { message, mut body } => {
                let bytes = frame::encode_chunk(&message, &mut body)?;
                if body.limit() > 0 {
                    self.queued.push_back(Send::Upload { message, body });
                }
                bytes
            }
            Send::Collection(stream, mut frames) => match frames.next() {
                Some(Ok(piece)) => {
                    self.queued.push_back(Send::Collection(stream, frames));
                    match piece {
                        Collected::Listing => return Ok(None),
                        Collected::Frame(bytes) => bytes,
                    }
                }
                Some(Err(message)) => frame::encode(&FromSandbox::Failed { stream, message }, &[])?,
                None => frame::encode(&FromSandbox::End { stream }, &[])?,
            },
        }))
    }
}
