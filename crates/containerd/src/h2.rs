//! Single-active-stream synchronous HTTP/2 client
//! ([RFC 9113](https://www.rfc-editor.org/rfc/rfc9113.html)).

mod frame;

use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub(crate) use frame::H2Error;
use frame::{Flags, FrameHeader, FrameType, SettingId};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use stdx::Deadline;

use crate::hpack;

/// Reads and writes return `WouldBlock` until the stream can make progress.
/// Each wait and timeout header uses the same clock as the call's deadline.
pub(crate) trait Stream: io::Read + io::Write {
    type Deadline: Copy;

    fn remaining(&self, deadline: Self::Deadline) -> Option<Duration>;
    fn wait(&mut self, interest: Interest, deadline: Self::Deadline) -> Result<(), H2Error>;
}

pub(crate) enum Interest {
    Read,
    Write,
}

// Advertised local HTTP/2 settings: no dynamic HPACK table, 4 MiB recv window, 1 MiB frames.
const LOCAL_HEADER_TABLE_SIZE: u32 = 0;
const LOCAL_WINDOW_SIZE: u32 = 4 << 20;
const LOCAL_MAX_FRAME_SIZE: u32 = 1 << 20;
const WINDOW_UPDATE_THRESHOLD: u32 = 64 * 1024;
const _: () = assert!(
    LOCAL_WINDOW_SIZE > frame::DEFAULT_WINDOW_SIZE,
    "the connection's window grows by a WINDOW_UPDATE of the difference, which HTTP/2 needs to \
     be at least 1"
);
const _: () = assert!(
    LOCAL_MAX_FRAME_SIZE <= frame::MAX_SPEC_FRAME_SIZE,
    "HTTP/2 refuses a larger SETTINGS_MAX_FRAME_SIZE"
);
const _: () = assert!(
    WINDOW_UPDATE_THRESHOLD > 0 && WINDOW_UPDATE_THRESHOLD <= LOCAL_WINDOW_SIZE / 2,
    "a WINDOW_UPDATE adds at least 1, and comes while the peer can still send half the window"
);

// Upper bound on a reassembled HEADERS + CONTINUATION fragment block.
const MAX_HEADER_BLOCK_BYTES: usize = 64 * 1024;

// Per-call read cap so one noisy socket cannot starve another in a multi-fd poll loop, while
// keeping `ReadBuf` below glibc's 128 KiB `mmap` threshold on normal frames.
const INITIAL_READ_BUF: usize = 8 * 1024;
const READ_BATCH_LIMIT: usize = 64 * 1024;
const MAX_READ_BUF: usize = frame::HEADER_LEN + LOCAL_MAX_FRAME_SIZE as usize;
const _: () = assert!(
    INITIAL_READ_BUF <= READ_BATCH_LIMIT && READ_BATCH_LIMIT <= MAX_READ_BUF,
    "the read buffer grows from its start to a call's batch, and from there to a whole frame"
);

#[derive(Debug)]
pub(crate) enum StreamEvent<P> {
    Headers {
        stream_id: u32,
        headers: Vec<(String, String)>,
        end_stream: bool,
    },
    Data {
        stream_id: u32,
        payload: P,
        end_stream: bool,
    },
}

impl<P> StreamEvent<P> {
    fn map_payload<Q>(self, map: impl FnOnce(P) -> Q) -> StreamEvent<Q> {
        match self {
            Self::Headers {
                stream_id,
                headers,
                end_stream,
            } => StreamEvent::Headers {
                stream_id,
                headers,
                end_stream,
            },
            Self::Data {
                stream_id,
                payload,
                end_stream,
            } => StreamEvent::Data {
                stream_id,
                payload: map(payload),
                end_stream,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadProgress {
    Data,
    WouldBlock,
    Eof,
}

struct PendingHeaders {
    stream_id: u32,
    end_stream: bool,
    block: Vec<u8>,
}

/// Reusable pre-initialized read buffer holding live unread bytes in `buf[pos..end]`.
struct ReadBuf {
    buf: Vec<u8>,
    pos: usize,
    end: usize,
}

impl ReadBuf {
    fn new() -> Self {
        Self {
            buf: vec![0_u8; INITIAL_READ_BUF],
            pos: 0,
            end: 0,
        }
    }

    fn slice(&self, range: Range<usize>) -> &[u8] {
        &self.buf[range]
    }

    fn has_complete_frame(&self) -> bool {
        let unread = &self.buf[self.pos..self.end];
        let Some(length) = FrameHeader::peek_length(unread) else {
            return false;
        };
        let max_len = usize::try_from(LOCAL_MAX_FRAME_SIZE).unwrap_or(1 << 20);
        length > max_len || unread.len() >= frame::HEADER_LEN + length
    }

    fn take_frame(&mut self) -> Result<Option<(FrameHeader, Range<usize>)>, H2Error> {
        let unread = &self.buf[self.pos..self.end];
        let Some(length) = FrameHeader::peek_length(unread) else {
            return Ok(None);
        };
        let max_len = usize::try_from(LOCAL_MAX_FRAME_SIZE).unwrap_or(1 << 20);
        if length > max_len {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 frame length {length} exceeds advertised max {LOCAL_MAX_FRAME_SIZE}"
            )));
        }
        if unread.len() < frame::HEADER_LEN + length {
            return Ok(None);
        }
        let header = FrameHeader::parse(&unread[..frame::HEADER_LEN]);
        let start = self.pos + frame::HEADER_LEN;
        let end = start + length;
        self.pos = end;
        Ok(Some((header, start..end)))
    }

    fn compact(&mut self) {
        if self.pos == self.end {
            self.pos = 0;
            self.end = 0;
        } else if self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.end -= self.pos;
            self.pos = 0;
        }
    }

    fn fill(&mut self, stream: &mut impl io::Read) -> Result<ReadProgress, H2Error> {
        self.compact();
        let mut total = 0_usize;
        while total < READ_BATCH_LIMIT && self.end < MAX_READ_BUF {
            if self.end == self.buf.len() {
                let next_len = if self.buf.len() < READ_BATCH_LIMIT {
                    (self.buf.len() * 2).min(READ_BATCH_LIMIT)
                } else {
                    self.buf
                        .len()
                        .saturating_add(READ_BATCH_LIMIT)
                        .min(MAX_READ_BUF)
                };
                self.buf.resize(next_len, 0);
            }
            let max_read = (READ_BATCH_LIMIT - total).min(self.buf.len() - self.end);
            match stream.read(&mut self.buf[self.end..self.end + max_read]) {
                Ok(0) => {
                    return Ok(if total > 0 {
                        ReadProgress::Data
                    } else {
                        ReadProgress::Eof
                    });
                }
                Ok(n) => {
                    self.end += n;
                    total += n;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(if total > 0 {
                        ReadProgress::Data
                    } else {
                        ReadProgress::WouldBlock
                    });
                }
                Err(err) => {
                    if total > 0 {
                        return Ok(ReadProgress::Data);
                    }
                    return Err(H2Error::Io(err));
                }
            }
        }
        Ok(ReadProgress::Data)
    }
}

pub(crate) struct H2Conn<S = UnixStream> {
    stream: S,
    hpack: hpack::Decoder,
    next_stream_id: u32,
    active_stream_id: Option<u32>,
    peer_max_frame_size: usize,
    peer_initial_window_size: i64,
    peer_conn_window: i64,
    peer_stream_window: i64,
    conn_recv_consumed: u32,
    stream_recv_consumed: u32,
    goaway_received: bool,
    read: ReadBuf,
    pending_headers: Option<PendingHeaders>,
    pending_events: VecDeque<StreamEvent<Vec<u8>>>,
}

impl AsFd for H2Conn {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl<S: Stream> H2Conn<S> {
    pub(crate) fn open(stream: S, deadline: S::Deadline) -> Result<Self, H2Error> {
        let mut conn = Self {
            stream,
            hpack: hpack::Decoder::new(),
            next_stream_id: 1,
            active_stream_id: None,
            peer_max_frame_size: frame::DEFAULT_MAX_FRAME_SIZE,
            peer_initial_window_size: i64::from(frame::DEFAULT_WINDOW_SIZE),
            peer_conn_window: i64::from(frame::DEFAULT_WINDOW_SIZE),
            peer_stream_window: i64::from(frame::DEFAULT_WINDOW_SIZE),
            conn_recv_consumed: 0,
            stream_recv_consumed: 0,
            goaway_received: false,
            read: ReadBuf::new(),
            pending_headers: None,
            pending_events: VecDeque::new(),
        };

        let mut preface = Vec::with_capacity(frame::CLIENT_PREFACE.len() + 40);
        preface.extend_from_slice(frame::CLIENT_PREFACE);
        frame::append_settings(
            &mut preface,
            &[
                (SettingId::HeaderTableSize, LOCAL_HEADER_TABLE_SIZE),
                (SettingId::InitialWindowSize, LOCAL_WINDOW_SIZE),
                (SettingId::MaxFrameSize, LOCAL_MAX_FRAME_SIZE),
            ],
        );
        let conn_delta = LOCAL_WINDOW_SIZE - frame::DEFAULT_WINDOW_SIZE;
        preface.extend_from_slice(&frame::encode_window_update(0, conn_delta));
        conn.write_all(&preface, deadline)?;
        Ok(conn)
    }

    pub(crate) fn remaining(&self, deadline: S::Deadline) -> Result<Duration, H2Error> {
        self.stream.remaining(deadline).ok_or(H2Error::TimedOut)
    }

    pub(crate) fn has_buffered_data(&self) -> bool {
        !self.pending_events.is_empty() || self.read.has_complete_frame()
    }

    pub(crate) fn open_stream(
        &mut self,
        header_block: &[u8],
        deadline: S::Deadline,
    ) -> Result<u32, H2Error> {
        if self.active_stream_id.is_some() {
            return Err(H2Error::Protocol(
                "HTTP/2 connection already has an active stream".to_owned(),
            ));
        }
        if self.goaway_received {
            return Err(H2Error::Closed("peer sent HTTP/2 GOAWAY".to_owned()));
        }
        if self.next_stream_id > frame::MAX_STREAM_ID - 2 {
            return Err(H2Error::Closed("HTTP/2 stream IDs exhausted".to_owned()));
        }
        let stream_id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.saturating_add(2);
        self.active_stream_id = Some(stream_id);
        self.peer_stream_window = self.peer_initial_window_size;
        self.stream_recv_consumed = 0;

        let max_len = self.peer_max_frame_size;
        let mut offset = 0;
        let mut first = true;
        loop {
            let remaining = header_block.len().saturating_sub(offset);
            let chunk_len = remaining.min(max_len);
            let chunk = &header_block[offset..offset + chunk_len];
            offset += chunk_len;
            let is_last = offset >= header_block.len();
            let kind = if first {
                FrameType::Headers
            } else {
                FrameType::Continuation
            };
            let flags = if is_last {
                Flags::END_HEADERS
            } else {
                Flags::NONE
            };
            self.write_frame(kind, flags, stream_id, chunk, deadline)?;
            first = false;
            if is_last {
                break;
            }
        }
        Ok(stream_id)
    }

    pub(crate) fn send_data(
        &mut self,
        stream_id: u32,
        mut data: &[u8],
        end_stream: bool,
        deadline: S::Deadline,
    ) -> Result<(), H2Error> {
        if data.is_empty() {
            if end_stream {
                self.write_frame(FrameType::Data, Flags::END_STREAM, stream_id, &[], deadline)?;
            }
            return Ok(());
        }
        while !data.is_empty() {
            if self.peer_conn_window <= 0 || self.peer_stream_window <= 0 {
                if self.wait_for_send_window(stream_id, deadline)? {
                    return Ok(());
                }
                continue;
            }
            let conn_avail = usize::try_from(self.peer_conn_window).unwrap_or(0);
            let stream_avail = usize::try_from(self.peer_stream_window).unwrap_or(0);
            let chunk_len = data
                .len()
                .min(self.peer_max_frame_size)
                .min(conn_avail)
                .min(stream_avail);
            let (chunk, rest) = data.split_at(chunk_len);
            let flags = if rest.is_empty() && end_stream {
                Flags::END_STREAM
            } else {
                Flags::NONE
            };
            self.write_frame(FrameType::Data, flags, stream_id, chunk, deadline)?;
            let sent = i64::try_from(chunk.len()).unwrap_or(i64::MAX);
            self.peer_conn_window -= sent;
            self.peer_stream_window -= sent;
            data = rest;
        }
        Ok(())
    }

    pub(crate) fn finish_stream(&mut self, stream_id: u32) {
        if self.active_stream_id == Some(stream_id) {
            self.active_stream_id = None;
        }
    }

    pub(crate) fn next_event_with<E: From<H2Error>>(
        &mut self,
        deadline: S::Deadline,
        mut on_event: impl FnMut(StreamEvent<&[u8]>) -> Result<(), E>,
    ) -> Result<(), E> {
        loop {
            if self.poll_buffered_event_with(deadline, &mut on_event)? {
                return Ok(());
            }
            self.read_more(
                deadline,
                "peer closed HTTP/2 connection before stream ended",
            )?;
        }
    }

    pub(crate) fn try_fill_read_buf(&mut self) -> Result<ReadProgress, H2Error> {
        self.read.fill(&mut self.stream)
    }

    pub(crate) fn poll_buffered_event_with<E: From<H2Error>>(
        &mut self,
        deadline: S::Deadline,
        mut on_event: impl FnMut(StreamEvent<&[u8]>) -> Result<(), E>,
    ) -> Result<bool, E> {
        if let Some(event) = self.pending_events.pop_front() {
            match event {
                StreamEvent::Headers {
                    stream_id,
                    headers,
                    end_stream,
                } => on_event(StreamEvent::Headers {
                    stream_id,
                    headers,
                    end_stream,
                })?,
                StreamEvent::Data {
                    stream_id,
                    payload,
                    end_stream,
                } => on_event(StreamEvent::Data {
                    stream_id,
                    payload: &payload,
                    end_stream,
                })?,
            }
            return Ok(true);
        }
        while let Some((header, range)) = self.read.take_frame()? {
            if let Some(event) = self.dispatch_frame(header, range, deadline)? {
                on_event(event.map_payload(|range| self.read.slice(range)))?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_more(&mut self, deadline: S::Deadline, eof_message: &str) -> Result<(), H2Error> {
        self.remaining(deadline)?;
        match self.try_fill_read_buf()? {
            ReadProgress::Data => Ok(()),
            ReadProgress::Eof => Err(H2Error::Closed(eof_message.to_owned())),
            ReadProgress::WouldBlock => self.stream.wait(Interest::Read, deadline),
        }
    }

    fn wait_for_send_window(
        &mut self,
        stream_id: u32,
        deadline: S::Deadline,
    ) -> Result<bool, H2Error> {
        loop {
            while let Some((header, range)) = self.read.take_frame()? {
                if let Some(event) = self.dispatch_frame(header, range, deadline)? {
                    let aborted = matches!(
                        &event,
                        StreamEvent::Headers {
                            stream_id: sid,
                            end_stream: true,
                            ..
                        } if *sid == stream_id
                    );
                    let owned = event.map_payload(|range| self.read.slice(range).to_vec());
                    self.pending_events.push_back(owned);
                    if aborted {
                        return Ok(true);
                    }
                }
                if self.peer_conn_window > 0 && self.peer_stream_window > 0 {
                    return Ok(false);
                }
            }
            if self.peer_conn_window > 0 && self.peer_stream_window > 0 {
                return Ok(false);
            }
            self.read_more(
                deadline,
                "peer closed HTTP/2 connection while waiting for WINDOW_UPDATE",
            )?;
        }
    }

    fn dispatch_frame(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
        deadline: S::Deadline,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        if self.pending_headers.is_some() && header.kind != FrameType::Continuation {
            return Err(H2Error::Protocol(format!(
                "expected CONTINUATION frame, got frame type {}",
                header.kind.to_u8()
            )));
        }
        match header.kind {
            FrameType::Data => self.handle_data(header, range, deadline),
            FrameType::Headers => self.handle_headers(header, range),
            FrameType::Continuation => self.handle_continuation(header, range),
            FrameType::Settings => self.handle_settings(header, range, deadline).map(|()| None),
            FrameType::Ping => self.handle_ping(header, range, deadline).map(|()| None),
            FrameType::WindowUpdate => self.handle_window_update(header, range).map(|()| None),
            FrameType::RstStream => self.handle_rst_stream(header, range).map(|()| None),
            FrameType::GoAway => self.handle_goaway(header, range),
            // Unknown or extension frame types are ignored:
            // https://www.rfc-editor.org/rfc/rfc9113.html#section-4.1
            FrameType::Unknown(_) => Ok(None),
        }
    }

    fn handle_data(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
        deadline: S::Deadline,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        if header.stream_id == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 DATA frame received on stream 0".to_owned(),
            ));
        }
        let end_stream = header.flags.is_end_stream();
        let data_range = frame::strip_padding_range(&self.read.buf, range, header.flags)
            .map_err(H2Error::Protocol)?;
        let is_active = self.active_stream_id == Some(header.stream_id);
        let frame_len = u32::try_from(header.length).unwrap_or(0);
        if frame_len > 0 {
            self.conn_recv_consumed = self.conn_recv_consumed.saturating_add(frame_len);
            if !end_stream && is_active {
                self.stream_recv_consumed = self.stream_recv_consumed.saturating_add(frame_len);
            }
            let send_conn = self.conn_recv_consumed >= WINDOW_UPDATE_THRESHOLD;
            let send_stream =
                !end_stream && is_active && self.stream_recv_consumed >= WINDOW_UPDATE_THRESHOLD;
            if send_conn || send_stream {
                let mut updates = [0_u8; 26];
                let mut len = 0;
                if send_conn {
                    updates[len..len + 13]
                        .copy_from_slice(&frame::encode_window_update(0, self.conn_recv_consumed));
                    len += 13;
                    self.conn_recv_consumed = 0;
                }
                if send_stream {
                    updates[len..len + 13].copy_from_slice(&frame::encode_window_update(
                        header.stream_id,
                        self.stream_recv_consumed,
                    ));
                    len += 13;
                    self.stream_recv_consumed = 0;
                }
                self.write_all(&updates[..len], deadline)?;
            }
        }
        if !is_active || (data_range.is_empty() && !end_stream) {
            return Ok(None);
        }
        Ok(Some(StreamEvent::Data {
            stream_id: header.stream_id,
            payload: data_range,
            end_stream,
        }))
    }

    fn decode_headers_event(
        &mut self,
        stream_id: u32,
        range: Range<usize>,
        end_stream: bool,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        let headers = self
            .hpack
            .decode(self.read.slice(range))
            .map_err(H2Error::Protocol)?;
        Ok(Some(StreamEvent::Headers {
            stream_id,
            headers,
            end_stream,
        }))
    }

    fn handle_headers(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        if header.stream_id == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 HEADERS frame received on stream 0".to_owned(),
            ));
        }
        let unpadded = frame::strip_padding_range(&self.read.buf, range, header.flags)
            .map_err(H2Error::Protocol)?;
        let fragment = if header.flags.is_priority() {
            if unpadded.len() < 5 {
                return Err(H2Error::Protocol(
                    "HTTP/2 HEADERS frame with PRIORITY flag is shorter than 5 bytes".to_owned(),
                ));
            }
            unpadded.start + 5..unpadded.end
        } else {
            unpadded
        };
        if fragment.len() > MAX_HEADER_BLOCK_BYTES {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 header block exceeds {MAX_HEADER_BLOCK_BYTES}-byte cap"
            )));
        }
        let end_stream = header.flags.is_end_stream();
        if header.flags.is_end_headers() {
            return self.decode_headers_event(header.stream_id, fragment, end_stream);
        }
        self.pending_headers = Some(PendingHeaders {
            stream_id: header.stream_id,
            end_stream,
            block: self.read.slice(fragment).to_vec(),
        });
        Ok(None)
    }

    fn handle_continuation(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        let Some(mut pending) = self.pending_headers.take() else {
            return Err(H2Error::Protocol(
                "unexpected HTTP/2 CONTINUATION frame without preceding HEADERS".to_owned(),
            ));
        };
        if pending.stream_id != header.stream_id {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 CONTINUATION stream {} does not match HEADERS stream {}",
                header.stream_id, pending.stream_id
            )));
        }
        let payload = self.read.slice(range);
        if pending.block.len().saturating_add(payload.len()) > MAX_HEADER_BLOCK_BYTES {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 header block exceeds {MAX_HEADER_BLOCK_BYTES}-byte cap"
            )));
        }
        pending.block.extend_from_slice(payload);
        if header.flags.is_end_headers() {
            let headers = self
                .hpack
                .decode(&pending.block)
                .map_err(H2Error::Protocol)?;
            return Ok(Some(StreamEvent::Headers {
                stream_id: pending.stream_id,
                headers,
                end_stream: pending.end_stream,
            }));
        }
        self.pending_headers = Some(pending);
        Ok(None)
    }

    fn handle_settings(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
        deadline: S::Deadline,
    ) -> Result<(), H2Error> {
        if header.stream_id != 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 SETTINGS frame must use stream 0".to_owned(),
            ));
        }
        if header.flags.is_ack() {
            if !range.is_empty() {
                return Err(H2Error::Protocol(
                    "HTTP/2 SETTINGS ACK frame must have empty payload".to_owned(),
                ));
            }
            return Ok(());
        }
        if !range.len().is_multiple_of(6) {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 SETTINGS payload length {} is not a multiple of 6",
                range.len()
            )));
        }
        let mut cursor = range.start;
        while cursor < range.end {
            let pair = self.read.slice(cursor..cursor + 6);
            let id = SettingId::from_u16(u16::from_be_bytes([pair[0], pair[1]]));
            let val = u32::from_be_bytes([pair[2], pair[3], pair[4], pair[5]]);
            cursor += 6;
            self.apply_peer_setting(id, val)?;
        }
        self.write_frame(FrameType::Settings, Flags::ACK, 0, &[], deadline)
    }

    fn apply_peer_setting(&mut self, id: SettingId, val: u32) -> Result<(), H2Error> {
        match id {
            SettingId::InitialWindowSize => {
                let new_win = i64::from(val);
                if new_win > frame::MAX_FLOW_WINDOW {
                    return Err(H2Error::Protocol(format!(
                        "peer SETTINGS_INITIAL_WINDOW_SIZE {val} exceeds 2^31-1"
                    )));
                }
                let delta = new_win - self.peer_initial_window_size;
                self.peer_initial_window_size = new_win;
                if self.active_stream_id.is_some() {
                    self.peer_stream_window += delta;
                    if self.peer_stream_window > frame::MAX_FLOW_WINDOW {
                        return Err(H2Error::Protocol(
                            "HTTP/2 stream send window overflowed".to_owned(),
                        ));
                    }
                }
            }
            SettingId::MaxFrameSize => {
                if !(16_384..=frame::MAX_SPEC_FRAME_SIZE).contains(&val) {
                    return Err(H2Error::Protocol(format!(
                        "peer SETTINGS_MAX_FRAME_SIZE {val} is out of RFC 9113 range"
                    )));
                }
                self.peer_max_frame_size =
                    usize::try_from(val).unwrap_or(frame::DEFAULT_MAX_FRAME_SIZE);
            }
            SettingId::HeaderTableSize | SettingId::Unknown(_) => {}
        }
        Ok(())
    }

    fn handle_ping(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
        deadline: S::Deadline,
    ) -> Result<(), H2Error> {
        if header.stream_id != 0 || range.len() != 8 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 PING frame (must be 8 bytes on stream 0)".to_owned(),
            ));
        }
        if header.flags.is_ack() {
            return Ok(());
        }
        let mut opaque = [0_u8; 8];
        opaque.copy_from_slice(self.read.slice(range));
        self.write_frame(FrameType::Ping, Flags::ACK, 0, &opaque, deadline)
    }

    fn handle_window_update(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
    ) -> Result<(), H2Error> {
        if range.len() != 4 {
            return Err(H2Error::Protocol(
                "HTTP/2 WINDOW_UPDATE payload must be 4 bytes".to_owned(),
            ));
        }
        let payload = self.read.slice(range);
        let inc = i64::from(u32::from_be_bytes([
            payload[0] & 0x7f,
            payload[1],
            payload[2],
            payload[3],
        ]));
        if inc == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 WINDOW_UPDATE increment must be non-zero".to_owned(),
            ));
        }
        if header.stream_id == 0 {
            self.peer_conn_window += inc;
            if self.peer_conn_window > frame::MAX_FLOW_WINDOW {
                return Err(H2Error::Protocol(
                    "HTTP/2 connection send window overflowed".to_owned(),
                ));
            }
        } else if self.active_stream_id == Some(header.stream_id) {
            self.peer_stream_window += inc;
            if self.peer_stream_window > frame::MAX_FLOW_WINDOW {
                return Err(H2Error::Protocol(
                    "HTTP/2 stream send window overflowed".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn handle_rst_stream(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
    ) -> Result<(), H2Error> {
        if header.stream_id == 0 || range.len() != 4 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 RST_STREAM frame".to_owned(),
            ));
        }
        let payload = self.read.slice(range);
        let code = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if self.active_stream_id == Some(header.stream_id) {
            // RST_STREAM transitions the stream to closed:
            // https://www.rfc-editor.org/rfc/rfc9113.html#section-5.1
            self.active_stream_id = None;
            return Err(H2Error::RstStream {
                stream_id: header.stream_id,
                code,
            });
        }
        Ok(())
    }

    fn handle_goaway(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        if header.stream_id != 0 || range.len() < 8 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 GOAWAY frame".to_owned(),
            ));
        }
        let payload = self.read.slice(range);
        let last_stream_id =
            u32::from_be_bytes([payload[0] & 0x7f, payload[1], payload[2], payload[3]]);
        let code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        // NO_ERROR GOAWAY allows in-flight streams <= last_stream_id to finish:
        // https://www.rfc-editor.org/rfc/rfc9113.html#section-6.8
        if code == 0
            && self
                .active_stream_id
                .is_some_and(|sid| sid <= last_stream_id)
        {
            self.goaway_received = true;
            return Ok(None);
        }
        let debug = String::from_utf8_lossy(&payload[8..]).into_owned();
        Err(H2Error::GoAway {
            last_stream_id,
            code,
            debug,
        })
    }

    fn write_frame(
        &mut self,
        kind: FrameType,
        flags: Flags,
        stream_id: u32,
        payload: &[u8],
        deadline: S::Deadline,
    ) -> Result<(), H2Error> {
        let max_spec = usize::try_from(frame::MAX_SPEC_FRAME_SIZE).unwrap_or(usize::MAX);
        if payload.len() > max_spec {
            return Err(H2Error::Protocol(format!(
                "outgoing HTTP/2 frame length {} exceeds 24-bit limit {}",
                payload.len(),
                frame::MAX_SPEC_FRAME_SIZE
            )));
        }
        let header = FrameHeader {
            length: payload.len(),
            kind,
            flags,
            stream_id,
        }
        .encode();
        let mut buf = Vec::with_capacity(frame::HEADER_LEN + payload.len());
        buf.extend_from_slice(&header);
        buf.extend_from_slice(payload);
        self.write_all(&buf, deadline)
    }

    fn write_all(&mut self, mut buf: &[u8], deadline: S::Deadline) -> Result<(), H2Error> {
        while !buf.is_empty() {
            self.remaining(deadline)?;
            match self.stream.write(buf) {
                Ok(0) => {
                    return Err(H2Error::Closed(
                        "peer closed HTTP/2 connection during write".to_owned(),
                    ));
                }
                Ok(n) => buf = &buf[n..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    self.stream.wait(Interest::Write, deadline)?;
                }
                Err(err) => return Err(H2Error::Io(err)),
            }
        }
        Ok(())
    }
}

impl Stream for UnixStream {
    type Deadline = Deadline;

    fn remaining(&self, deadline: Deadline) -> Option<Duration> {
        deadline.remaining()
    }

    fn wait(&mut self, interest: Interest, deadline: Deadline) -> Result<(), H2Error> {
        let events = match interest {
            Interest::Read => PollFlags::IN,
            Interest::Write => PollFlags::OUT,
        };
        let mut polled = [PollFd::new(self, events)];
        loop {
            let timeout = deadline_timespec(deadline)?;
            match event::poll(&mut polled, Some(&timeout)) {
                Ok(0) => return Err(H2Error::TimedOut),
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => {}
                Err(err) => return Err(H2Error::Io(err.into())),
            }
        }
    }
}

pub(crate) fn deadline_timespec(deadline: Deadline) -> Result<Timespec, H2Error> {
    let left = deadline.remaining().ok_or(H2Error::TimedOut)?;
    Ok(duration_to_timespec(left))
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec::try_from(duration).unwrap_or(Timespec {
        tv_sec: i64::MAX,
        tv_nsec: 0,
    })
}
