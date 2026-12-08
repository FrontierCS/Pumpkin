//! Single-active-stream synchronous HTTP/2 client (RFC 9113) over a Unix domain socket.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use stdx::Deadline;

use crate::hpack;

// RFC 9113 §3.4, §4.1, §6: connection preface, frame types/flags, settings, and limits.
const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const FRAME_HEADER_LEN: usize = 9;

const FRAME_DATA: u8 = 0x0;
const FRAME_HEADERS: u8 = 0x1;
const FRAME_RST_STREAM: u8 = 0x3;
const FRAME_SETTINGS: u8 = 0x4;
const FRAME_PING: u8 = 0x6;
const FRAME_GOAWAY: u8 = 0x7;
const FRAME_WINDOW_UPDATE: u8 = 0x8;
const FRAME_CONTINUATION: u8 = 0x9;

const FLAG_END_STREAM: u8 = 0x01;
const FLAG_ACK: u8 = 0x01;
const FLAG_END_HEADERS: u8 = 0x04;
const FLAG_PADDED: u8 = 0x08;
const FLAG_PRIORITY: u8 = 0x20;

const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;

const DEFAULT_WINDOW_SIZE: u32 = 65_535;
const DEFAULT_MAX_FRAME_SIZE: usize = 16_384;
const MAX_SPEC_FRAME_SIZE: u32 = 16_777_215;
const MAX_FLOW_WINDOW: i64 = 0x7fff_ffff;
const MAX_STREAM_ID: u32 = 0x7fff_ffff;

// Advertised local HTTP/2 settings: no dynamic HPACK table, 4 MiB recv window, 1 MiB frames.
const LOCAL_HEADER_TABLE_SIZE: u32 = 0;
const LOCAL_WINDOW_SIZE: u32 = 4 << 20;
const LOCAL_MAX_FRAME_SIZE: u32 = 1 << 20;
const WINDOW_UPDATE_THRESHOLD: u32 = 64 * 1024;
const _: () = assert!(LOCAL_WINDOW_SIZE > DEFAULT_WINDOW_SIZE);
const _: () = assert!(LOCAL_MAX_FRAME_SIZE <= MAX_SPEC_FRAME_SIZE);
const _: () =
    assert!(WINDOW_UPDATE_THRESHOLD > 0 && WINDOW_UPDATE_THRESHOLD <= LOCAL_WINDOW_SIZE / 2);

// Upper bound on a reassembled HEADERS + CONTINUATION fragment block.
const MAX_HEADER_BLOCK_BYTES: usize = 64 * 1024;

// Per-call read cap so one noisy socket cannot starve another in a multi-fd poll loop.
const READ_BATCH_LIMIT: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) enum H2Error {
    Io(io::Error),
    TimedOut,
    Closed(String),
    Protocol(String),
    RstStream {
        stream_id: u32,
        code: u32,
    },
    GoAway {
        last_stream_id: u32,
        code: u32,
        debug: String,
    },
}

impl fmt::Display for H2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => fmt::Display::fmt(err, f),
            Self::TimedOut => write!(f, "HTTP/2 operation timed out"),
            Self::Closed(msg) | Self::Protocol(msg) => f.write_str(msg),
            Self::RstStream { stream_id, code } => write!(
                f,
                "HTTP/2 stream {stream_id} reset with {} (code {code})",
                h2_error_name(*code)
            ),
            Self::GoAway {
                last_stream_id,
                code,
                debug,
            } => {
                write!(
                    f,
                    "HTTP/2 GOAWAY (last_stream_id={last_stream_id}, {} (code {code}))",
                    h2_error_name(*code)
                )?;
                if !debug.is_empty() {
                    write!(f, ": {debug}")?;
                }
                Ok(())
            }
        }
    }
}

fn h2_error_name(code: u32) -> &'static str {
    match code {
        0x0 => "NO_ERROR",
        0x1 => "PROTOCOL_ERROR",
        0x2 => "INTERNAL_ERROR",
        0x3 => "FLOW_CONTROL_ERROR",
        0x4 => "SETTINGS_TIMEOUT",
        0x5 => "STREAM_CLOSED",
        0x6 => "FRAME_SIZE_ERROR",
        0x7 => "REFUSED_STREAM",
        0x8 => "CANCEL",
        0x9 => "COMPRESSION_ERROR",
        0xa => "CONNECT_ERROR",
        0xb => "ENHANCE_YOUR_CALM",
        0xc => "INADEQUATE_SECURITY",
        0xd => "HTTP_1_1_REQUIRED",
        _ => "UNKNOWN_ERROR",
    }
}

#[derive(Debug)]
pub(crate) enum StreamEvent {
    Headers {
        stream_id: u32,
        headers: Vec<(String, String)>,
        end_stream: bool,
    },
    Data {
        stream_id: u32,
        payload: Vec<u8>,
        end_stream: bool,
    },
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

struct FrameHeader {
    length: usize,
    frame_type: u8,
    flags: u8,
    stream_id: u32,
}

pub(crate) struct H2Conn {
    stream: UnixStream,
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
    read_buf: Vec<u8>,
    read_pos: usize,
    pending_headers: Option<PendingHeaders>,
    pending_events: VecDeque<StreamEvent>,
}

impl AsFd for H2Conn {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl H2Conn {
    pub(crate) fn connect(socket: &Path, deadline: Option<Deadline>) -> Result<Self, H2Error> {
        let stream = UnixStream::connect(socket).map_err(H2Error::Io)?;
        stream.set_nonblocking(true).map_err(H2Error::Io)?;

        let mut conn = Self {
            stream,
            hpack: hpack::Decoder::new(),
            next_stream_id: 1,
            active_stream_id: None,
            peer_max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            peer_initial_window_size: i64::from(DEFAULT_WINDOW_SIZE),
            peer_conn_window: i64::from(DEFAULT_WINDOW_SIZE),
            peer_stream_window: i64::from(DEFAULT_WINDOW_SIZE),
            conn_recv_consumed: 0,
            stream_recv_consumed: 0,
            goaway_received: false,
            read_buf: Vec::with_capacity(8 * 1024),
            read_pos: 0,
            pending_headers: None,
            pending_events: VecDeque::new(),
        };

        let mut preface = Vec::with_capacity(CLIENT_PREFACE.len() + 40);
        preface.extend_from_slice(CLIENT_PREFACE);
        append_settings_frame(
            &mut preface,
            &[
                (SETTINGS_HEADER_TABLE_SIZE, LOCAL_HEADER_TABLE_SIZE),
                (SETTINGS_INITIAL_WINDOW_SIZE, LOCAL_WINDOW_SIZE),
                (SETTINGS_MAX_FRAME_SIZE, LOCAL_MAX_FRAME_SIZE),
            ],
        );
        let conn_delta = LOCAL_WINDOW_SIZE - DEFAULT_WINDOW_SIZE;
        append_window_update_frame(&mut preface, 0, conn_delta);
        conn.write_all(&preface, deadline)?;
        Ok(conn)
    }

    pub(crate) fn has_buffered_data(&self) -> bool {
        !self.pending_events.is_empty() || self.has_complete_buffered_frame()
    }

    fn peek_frame_length(&self) -> Option<usize> {
        let avail = self.read_buf.len().saturating_sub(self.read_pos);
        if avail < FRAME_HEADER_LEN {
            return None;
        }
        let hdr = &self.read_buf[self.read_pos..self.read_pos + FRAME_HEADER_LEN];
        Some((usize::from(hdr[0]) << 16) | (usize::from(hdr[1]) << 8) | usize::from(hdr[2]))
    }

    fn has_complete_buffered_frame(&self) -> bool {
        let Some(length) = self.peek_frame_length() else {
            return false;
        };
        let max_len = usize::try_from(LOCAL_MAX_FRAME_SIZE).unwrap_or(1 << 20);
        length > max_len
            || self.read_buf.len().saturating_sub(self.read_pos) >= FRAME_HEADER_LEN + length
    }

    pub(crate) fn open_stream(
        &mut self,
        header_block: &[u8],
        deadline: Option<Deadline>,
    ) -> Result<u32, H2Error> {
        if self.active_stream_id.is_some() {
            return Err(H2Error::Protocol(
                "HTTP/2 connection already has an active stream".to_owned(),
            ));
        }
        if self.goaway_received {
            return Err(H2Error::Closed("peer sent HTTP/2 GOAWAY".to_owned()));
        }
        if self.next_stream_id > MAX_STREAM_ID - 2 {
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
            let frame_type = if first {
                FRAME_HEADERS
            } else {
                FRAME_CONTINUATION
            };
            let flags = if is_last { FLAG_END_HEADERS } else { 0 };
            self.write_frame(frame_type, flags, stream_id, chunk, deadline)?;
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
        deadline: Option<Deadline>,
    ) -> Result<(), H2Error> {
        if data.is_empty() {
            if end_stream {
                self.write_frame(FRAME_DATA, FLAG_END_STREAM, stream_id, &[], deadline)?;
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
                FLAG_END_STREAM
            } else {
                0
            };
            self.write_frame(FRAME_DATA, flags, stream_id, chunk, deadline)?;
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

    pub(crate) fn next_event(
        &mut self,
        deadline: Option<Deadline>,
    ) -> Result<StreamEvent, H2Error> {
        loop {
            if let Some(event) = self.poll_buffered_event(deadline)? {
                return Ok(event);
            }
            self.read_more(
                deadline,
                "peer closed HTTP/2 connection before stream ended",
            )?;
        }
    }

    pub(crate) fn try_fill_read_buf(&mut self) -> Result<ReadProgress, H2Error> {
        self.compact_read_buf();
        let mut total = 0_usize;
        let mut scratch = [0_u8; 8192];
        while total < READ_BATCH_LIMIT {
            match self.stream.read(&mut scratch) {
                Ok(0) => {
                    return Ok(if total > 0 {
                        ReadProgress::Data
                    } else {
                        ReadProgress::Eof
                    });
                }
                Ok(n) => {
                    self.read_buf.extend_from_slice(&scratch[..n]);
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

    pub(crate) fn poll_buffered_event(
        &mut self,
        deadline: Option<Deadline>,
    ) -> Result<Option<StreamEvent>, H2Error> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(Some(event));
        }
        while let Some((header, payload)) = self.take_buffered_frame()? {
            if let Some(event) = self.dispatch_frame(&header, &payload, deadline)? {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    fn read_more(&mut self, deadline: Option<Deadline>, eof_message: &str) -> Result<(), H2Error> {
        match self.try_fill_read_buf()? {
            ReadProgress::Data => Ok(()),
            ReadProgress::Eof => Err(H2Error::Closed(eof_message.to_owned())),
            ReadProgress::WouldBlock => poll_single(&self.stream, PollFlags::IN, deadline),
        }
    }

    fn wait_for_send_window(
        &mut self,
        stream_id: u32,
        deadline: Option<Deadline>,
    ) -> Result<bool, H2Error> {
        loop {
            while let Some((header, payload)) = self.take_buffered_frame()? {
                if let Some(event) = self.dispatch_frame(&header, &payload, deadline)? {
                    let aborted = matches!(
                        &event,
                        StreamEvent::Headers {
                            stream_id: sid,
                            end_stream: true,
                            ..
                        } if *sid == stream_id
                    );
                    self.pending_events.push_back(event);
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

    fn take_buffered_frame(&mut self) -> Result<Option<(FrameHeader, Vec<u8>)>, H2Error> {
        let Some(length) = self.peek_frame_length() else {
            return Ok(None);
        };
        let max_len = usize::try_from(LOCAL_MAX_FRAME_SIZE).unwrap_or(1 << 20);
        if length > max_len {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 frame length {length} exceeds advertised max {LOCAL_MAX_FRAME_SIZE}"
            )));
        }
        if self.read_buf.len().saturating_sub(self.read_pos) < FRAME_HEADER_LEN + length {
            return Ok(None);
        }
        let hdr = &self.read_buf[self.read_pos..self.read_pos + FRAME_HEADER_LEN];
        let header = FrameHeader {
            length,
            frame_type: hdr[3],
            flags: hdr[4],
            stream_id: u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]),
        };
        let start = self.read_pos + FRAME_HEADER_LEN;
        let payload = self.read_buf[start..start + length].to_vec();
        self.read_pos = start + length;
        self.compact_read_buf();
        Ok(Some((header, payload)))
    }

    fn compact_read_buf(&mut self) {
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= 4096 {
            self.read_buf.drain(..self.read_pos);
            self.read_pos = 0;
        }
    }

    fn dispatch_frame(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        deadline: Option<Deadline>,
    ) -> Result<Option<StreamEvent>, H2Error> {
        if self.pending_headers.is_some() && header.frame_type != FRAME_CONTINUATION {
            return Err(H2Error::Protocol(format!(
                "expected CONTINUATION frame, got frame type {}",
                header.frame_type
            )));
        }
        match header.frame_type {
            FRAME_DATA => self.handle_data(header, payload, deadline),
            FRAME_HEADERS => self.handle_headers(header, payload),
            FRAME_CONTINUATION => self.handle_continuation(header, payload),
            FRAME_SETTINGS => self
                .handle_settings(header, payload, deadline)
                .map(|()| None),
            FRAME_PING => self.handle_ping(header, payload, deadline).map(|()| None),
            FRAME_WINDOW_UPDATE => self.handle_window_update(header, payload).map(|()| None),
            FRAME_RST_STREAM => self.handle_rst_stream(header, payload).map(|()| None),
            FRAME_GOAWAY => self.handle_goaway(header, payload),
            // RFC 9113 §4.1: unknown or extension frame types are ignored.
            _ => Ok(None),
        }
    }

    fn handle_data(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        deadline: Option<Deadline>,
    ) -> Result<Option<StreamEvent>, H2Error> {
        if header.stream_id == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 DATA frame received on stream 0".to_owned(),
            ));
        }
        let end_stream = header.flags & FLAG_END_STREAM != 0;
        let data =
            strip_padding(payload, header.flags & FLAG_PADDED != 0).map_err(H2Error::Protocol)?;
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
                let mut updates = Vec::with_capacity(26);
                if send_conn {
                    append_window_update_frame(&mut updates, 0, self.conn_recv_consumed);
                    self.conn_recv_consumed = 0;
                }
                if send_stream {
                    append_window_update_frame(
                        &mut updates,
                        header.stream_id,
                        self.stream_recv_consumed,
                    );
                    self.stream_recv_consumed = 0;
                }
                self.write_all(&updates, deadline)?;
            }
        }
        if !is_active || (data.is_empty() && !end_stream) {
            return Ok(None);
        }
        Ok(Some(StreamEvent::Data {
            stream_id: header.stream_id,
            payload: data.to_vec(),
            end_stream,
        }))
    }

    fn decode_headers_event(
        &mut self,
        stream_id: u32,
        block: &[u8],
        end_stream: bool,
    ) -> Result<Option<StreamEvent>, H2Error> {
        let headers = self.hpack.decode(block).map_err(H2Error::Protocol)?;
        Ok(Some(StreamEvent::Headers {
            stream_id,
            headers,
            end_stream,
        }))
    }

    fn handle_headers(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
    ) -> Result<Option<StreamEvent>, H2Error> {
        if header.stream_id == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 HEADERS frame received on stream 0".to_owned(),
            ));
        }
        let unpadded =
            strip_padding(payload, header.flags & FLAG_PADDED != 0).map_err(H2Error::Protocol)?;
        let fragment = if header.flags & FLAG_PRIORITY != 0 {
            if unpadded.len() < 5 {
                return Err(H2Error::Protocol(
                    "HTTP/2 HEADERS frame with PRIORITY flag is shorter than 5 bytes".to_owned(),
                ));
            }
            &unpadded[5..]
        } else {
            unpadded
        };
        if fragment.len() > MAX_HEADER_BLOCK_BYTES {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 header block exceeds {MAX_HEADER_BLOCK_BYTES}-byte cap"
            )));
        }
        let end_stream = header.flags & FLAG_END_STREAM != 0;
        if header.flags & FLAG_END_HEADERS != 0 {
            return self.decode_headers_event(header.stream_id, fragment, end_stream);
        }
        self.pending_headers = Some(PendingHeaders {
            stream_id: header.stream_id,
            end_stream,
            block: fragment.to_vec(),
        });
        Ok(None)
    }

    fn handle_continuation(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
    ) -> Result<Option<StreamEvent>, H2Error> {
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
        if pending.block.len().saturating_add(payload.len()) > MAX_HEADER_BLOCK_BYTES {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 header block exceeds {MAX_HEADER_BLOCK_BYTES}-byte cap"
            )));
        }
        pending.block.extend_from_slice(payload);
        if header.flags & FLAG_END_HEADERS != 0 {
            return self.decode_headers_event(
                pending.stream_id,
                &pending.block,
                pending.end_stream,
            );
        }
        self.pending_headers = Some(pending);
        Ok(None)
    }

    fn handle_settings(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        deadline: Option<Deadline>,
    ) -> Result<(), H2Error> {
        if header.stream_id != 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 SETTINGS frame must use stream 0".to_owned(),
            ));
        }
        if header.flags & FLAG_ACK != 0 {
            if !payload.is_empty() {
                return Err(H2Error::Protocol(
                    "HTTP/2 SETTINGS ACK frame must have empty payload".to_owned(),
                ));
            }
            return Ok(());
        }
        if !payload.len().is_multiple_of(6) {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 SETTINGS payload length {} is not a multiple of 6",
                payload.len()
            )));
        }
        for pair in payload.as_chunks::<6>().0 {
            let id = u16::from_be_bytes([pair[0], pair[1]]);
            let val = u32::from_be_bytes([pair[2], pair[3], pair[4], pair[5]]);
            self.apply_peer_setting(id, val)?;
        }
        self.write_frame(FRAME_SETTINGS, FLAG_ACK, 0, &[], deadline)
    }

    fn apply_peer_setting(&mut self, id: u16, val: u32) -> Result<(), H2Error> {
        match id {
            SETTINGS_INITIAL_WINDOW_SIZE => {
                let new_win = i64::from(val);
                if new_win > MAX_FLOW_WINDOW {
                    return Err(H2Error::Protocol(format!(
                        "peer SETTINGS_INITIAL_WINDOW_SIZE {val} exceeds 2^31-1"
                    )));
                }
                let delta = new_win - self.peer_initial_window_size;
                self.peer_initial_window_size = new_win;
                if self.active_stream_id.is_some() {
                    self.peer_stream_window += delta;
                    if self.peer_stream_window > MAX_FLOW_WINDOW {
                        return Err(H2Error::Protocol(
                            "HTTP/2 stream send window overflowed".to_owned(),
                        ));
                    }
                }
            }
            SETTINGS_MAX_FRAME_SIZE => {
                if !(16_384..=MAX_SPEC_FRAME_SIZE).contains(&val) {
                    return Err(H2Error::Protocol(format!(
                        "peer SETTINGS_MAX_FRAME_SIZE {val} is out of RFC 9113 range"
                    )));
                }
                self.peer_max_frame_size = usize::try_from(val).unwrap_or(DEFAULT_MAX_FRAME_SIZE);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_ping(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        deadline: Option<Deadline>,
    ) -> Result<(), H2Error> {
        if header.stream_id != 0 || payload.len() != 8 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 PING frame (must be 8 bytes on stream 0)".to_owned(),
            ));
        }
        if header.flags & FLAG_ACK != 0 {
            return Ok(());
        }
        self.write_frame(FRAME_PING, FLAG_ACK, 0, payload, deadline)
    }

    fn handle_window_update(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
    ) -> Result<(), H2Error> {
        if payload.len() != 4 {
            return Err(H2Error::Protocol(
                "HTTP/2 WINDOW_UPDATE payload must be 4 bytes".to_owned(),
            ));
        }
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
            if self.peer_conn_window > MAX_FLOW_WINDOW {
                return Err(H2Error::Protocol(
                    "HTTP/2 connection send window overflowed".to_owned(),
                ));
            }
        } else if self.active_stream_id == Some(header.stream_id) {
            self.peer_stream_window += inc;
            if self.peer_stream_window > MAX_FLOW_WINDOW {
                return Err(H2Error::Protocol(
                    "HTTP/2 stream send window overflowed".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn handle_rst_stream(&self, header: &FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if header.stream_id == 0 || payload.len() != 4 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 RST_STREAM frame".to_owned(),
            ));
        }
        let code = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if self.active_stream_id == Some(header.stream_id) {
            return Err(H2Error::RstStream {
                stream_id: header.stream_id,
                code,
            });
        }
        Ok(())
    }

    fn handle_goaway(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
    ) -> Result<Option<StreamEvent>, H2Error> {
        if header.stream_id != 0 || payload.len() < 8 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 GOAWAY frame".to_owned(),
            ));
        }
        let last_stream_id =
            u32::from_be_bytes([payload[0] & 0x7f, payload[1], payload[2], payload[3]]);
        let code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        // RFC 9113 §6.8: NO_ERROR GOAWAY allows in-flight streams <= last_stream_id to finish.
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
        frame_type: u8,
        flags: u8,
        stream_id: u32,
        payload: &[u8],
        deadline: Option<Deadline>,
    ) -> Result<(), H2Error> {
        let max_spec = usize::try_from(MAX_SPEC_FRAME_SIZE).unwrap_or(usize::MAX);
        if payload.len() > max_spec {
            return Err(H2Error::Protocol(format!(
                "outgoing HTTP/2 frame length {} exceeds 24-bit limit {MAX_SPEC_FRAME_SIZE}",
                payload.len()
            )));
        }
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        append_frame_header(&mut buf, payload.len(), frame_type, flags, stream_id);
        buf.extend_from_slice(payload);
        self.write_all(&buf, deadline)
    }

    fn write_all(&mut self, mut buf: &[u8], deadline: Option<Deadline>) -> Result<(), H2Error> {
        while !buf.is_empty() {
            match self.stream.write(buf) {
                Ok(0) => {
                    return Err(H2Error::Closed(
                        "peer closed HTTP/2 connection during write".to_owned(),
                    ));
                }
                Ok(n) => buf = &buf[n..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    poll_single(&self.stream, PollFlags::OUT, deadline)?;
                }
                Err(err) => return Err(H2Error::Io(err)),
            }
        }
        Ok(())
    }
}

fn strip_padding(payload: &[u8], padded: bool) -> Result<&[u8], String> {
    if !padded {
        return Ok(payload);
    }
    let Some((&pad_byte, rest)) = payload.split_first() else {
        return Err("HTTP/2 PADDED frame has empty payload".to_owned());
    };
    let pad_len = usize::from(pad_byte);
    if pad_len > rest.len() {
        return Err(format!(
            "HTTP/2 padding length {pad_len} exceeds remaining payload {}",
            rest.len()
        ));
    }
    Ok(&rest[..rest.len() - pad_len])
}

fn append_frame_header(
    out: &mut Vec<u8>,
    length: usize,
    frame_type: u8,
    flags: u8,
    stream_id: u32,
) {
    let len_u32 = u32::try_from(length).unwrap_or(0);
    let len_bytes = len_u32.to_be_bytes();
    out.extend_from_slice(&len_bytes[1..4]);
    out.push(frame_type);
    out.push(flags);
    out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
}

fn append_settings_frame(out: &mut Vec<u8>, settings: &[(u16, u32)]) {
    append_frame_header(out, settings.len() * 6, FRAME_SETTINGS, 0, 0);
    for &(id, val) in settings {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&val.to_be_bytes());
    }
}

fn append_window_update_frame(out: &mut Vec<u8>, stream_id: u32, increment: u32) {
    append_frame_header(out, 4, FRAME_WINDOW_UPDATE, 0, stream_id);
    out.extend_from_slice(&(increment & 0x7fff_ffff).to_be_bytes());
}

fn poll_single(
    fd: &UnixStream,
    events: PollFlags,
    deadline: Option<Deadline>,
) -> Result<(), H2Error> {
    let mut polled = [PollFd::new(fd, events)];
    loop {
        let timeout = deadline_timespec(deadline)?;
        match event::poll(&mut polled, timeout.as_ref()) {
            Ok(0) => return Err(H2Error::TimedOut),
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(err) => return Err(H2Error::Io(err.into())),
        }
    }
}

pub(crate) fn deadline_timespec(deadline: Option<Deadline>) -> Result<Option<Timespec>, H2Error> {
    let Some(by) = deadline else {
        return Ok(None);
    };
    let left = by.remaining().ok_or(H2Error::TimedOut)?;
    Ok(Some(duration_to_timespec(left)))
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec::try_from(duration).unwrap_or(Timespec {
        tv_sec: i64::MAX,
        tv_nsec: 0,
    })
}
