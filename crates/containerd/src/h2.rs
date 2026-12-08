//! Single-active-stream synchronous HTTP/2 client (RFC 9113) over a Unix domain socket.

mod frame;

use std::collections::VecDeque;
use std::io::{self, Read as _, Write as _};
use std::ops::Range;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub(crate) use frame::H2Error;
use frame::{
    CLIENT_PREFACE, DEFAULT_MAX_FRAME_SIZE, DEFAULT_WINDOW_SIZE, FLAG_ACK, FLAG_END_HEADERS,
    FLAG_END_STREAM, FLAG_PADDED, FLAG_PRIORITY, FRAME_CONTINUATION, FRAME_DATA, FRAME_GOAWAY,
    FRAME_HEADER_LEN, FRAME_HEADERS, FRAME_PING, FRAME_RST_STREAM, FRAME_SETTINGS,
    FRAME_WINDOW_UPDATE, FrameHeader, MAX_FLOW_WINDOW, MAX_SPEC_FRAME_SIZE, MAX_STREAM_ID,
    SETTINGS_HEADER_TABLE_SIZE, SETTINGS_INITIAL_WINDOW_SIZE, SETTINGS_MAX_FRAME_SIZE,
    append_frame_header, append_settings_frame, append_window_update_frame, strip_padding_range,
    write_window_update_frame,
};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use stdx::Deadline;

use crate::hpack;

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

// Per-call read cap so one noisy socket cannot starve another in a multi-fd poll loop, while
// keeping `read_buf` below glibc's 128 KiB `mmap` threshold on normal frames.
const INITIAL_READ_BUF: usize = 8 * 1024;
const READ_BATCH_LIMIT: usize = 64 * 1024;
const MAX_READ_BUF: usize = FRAME_HEADER_LEN + LOCAL_MAX_FRAME_SIZE as usize;
const _: () = assert!(INITIAL_READ_BUF <= READ_BATCH_LIMIT && READ_BATCH_LIMIT <= MAX_READ_BUF);

#[derive(Debug)]
pub(crate) enum StreamEvent<'a> {
    Headers {
        stream_id: u32,
        headers: Vec<(String, String)>,
        end_stream: bool,
    },
    Data {
        stream_id: u32,
        payload: &'a [u8],
        end_stream: bool,
    },
}

#[derive(Debug)]
enum OwnedEvent {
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

enum Dispatched {
    None,
    Headers {
        stream_id: u32,
        headers: Vec<(String, String)>,
        end_stream: bool,
    },
    Data {
        stream_id: u32,
        range: Range<usize>,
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
    read_end: usize,
    pending_headers: Option<PendingHeaders>,
    pending_events: VecDeque<OwnedEvent>,
}

impl AsFd for H2Conn {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl H2Conn {
    pub(crate) fn connect(socket: &Path, deadline: Deadline) -> Result<Self, H2Error> {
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
            read_buf: vec![0_u8; INITIAL_READ_BUF],
            read_pos: 0,
            read_end: 0,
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
        let avail = self.read_end.saturating_sub(self.read_pos);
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
        length > max_len || self.read_end.saturating_sub(self.read_pos) >= FRAME_HEADER_LEN + length
    }

    pub(crate) fn open_stream(
        &mut self,
        header_block: &[u8],
        deadline: Deadline,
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
        deadline: Deadline,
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

    pub(crate) fn next_event_with<E>(
        &mut self,
        deadline: Deadline,
        map_h2: impl Fn(H2Error) -> E,
        mut on_event: impl FnMut(StreamEvent<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        loop {
            if self.poll_buffered_event_with(deadline, &map_h2, &mut on_event)? {
                return Ok(());
            }
            self.read_more(
                deadline,
                "peer closed HTTP/2 connection before stream ended",
            )
            .map_err(&map_h2)?;
        }
    }

    pub(crate) fn try_fill_read_buf(&mut self) -> Result<ReadProgress, H2Error> {
        self.compact_read_buf();
        let mut total = 0_usize;
        while total < READ_BATCH_LIMIT {
            if self.read_end == self.read_buf.len() {
                let next_len = if self.read_buf.len() < READ_BATCH_LIMIT {
                    (self.read_buf.len() * 2).min(READ_BATCH_LIMIT)
                } else {
                    self.read_buf
                        .len()
                        .saturating_add(READ_BATCH_LIMIT)
                        .min(MAX_READ_BUF)
                };
                if next_len == self.read_buf.len() {
                    return Err(H2Error::Protocol(format!(
                        "HTTP/2 read buffer reached {MAX_READ_BUF}-byte cap without a complete \
                         frame"
                    )));
                }
                self.read_buf.resize(next_len, 0);
            }
            let max_read = (READ_BATCH_LIMIT - total).min(self.read_buf.len() - self.read_end);
            match self
                .stream
                .read(&mut self.read_buf[self.read_end..self.read_end + max_read])
            {
                Ok(0) => {
                    return Ok(if total > 0 {
                        ReadProgress::Data
                    } else {
                        ReadProgress::Eof
                    });
                }
                Ok(n) => {
                    self.read_end += n;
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

    pub(crate) fn poll_buffered_event_with<E>(
        &mut self,
        deadline: Deadline,
        map_h2: impl Fn(H2Error) -> E,
        mut on_event: impl FnMut(StreamEvent<'_>) -> Result<(), E>,
    ) -> Result<bool, E> {
        if let Some(event) = self.pending_events.pop_front() {
            let borrowed = match event {
                OwnedEvent::Headers {
                    stream_id,
                    headers,
                    end_stream,
                } => StreamEvent::Headers {
                    stream_id,
                    headers,
                    end_stream,
                },
                OwnedEvent::Data {
                    stream_id,
                    ref payload,
                    end_stream,
                } => StreamEvent::Data {
                    stream_id,
                    payload,
                    end_stream,
                },
            };
            on_event(borrowed)?;
            return Ok(true);
        }
        while let Some((header, range)) = self.take_buffered_frame().map_err(&map_h2)? {
            match self
                .dispatch_frame(&header, range, deadline)
                .map_err(&map_h2)?
            {
                Dispatched::None => {}
                Dispatched::Headers {
                    stream_id,
                    headers,
                    end_stream,
                } => {
                    on_event(StreamEvent::Headers {
                        stream_id,
                        headers,
                        end_stream,
                    })?;
                    return Ok(true);
                }
                Dispatched::Data {
                    stream_id,
                    range,
                    end_stream,
                } => {
                    on_event(StreamEvent::Data {
                        stream_id,
                        payload: &self.read_buf[range],
                        end_stream,
                    })?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn read_more(&mut self, deadline: Deadline, eof_message: &str) -> Result<(), H2Error> {
        if deadline.remaining().is_none() {
            return Err(H2Error::TimedOut);
        }
        match self.try_fill_read_buf()? {
            ReadProgress::Data => Ok(()),
            ReadProgress::Eof => Err(H2Error::Closed(eof_message.to_owned())),
            ReadProgress::WouldBlock => poll_single(&self.stream, PollFlags::IN, deadline),
        }
    }

    fn wait_for_send_window(
        &mut self,
        stream_id: u32,
        deadline: Deadline,
    ) -> Result<bool, H2Error> {
        loop {
            while let Some((header, range)) = self.take_buffered_frame()? {
                match self.dispatch_frame(&header, range, deadline)? {
                    Dispatched::None => {}
                    Dispatched::Headers {
                        stream_id: sid,
                        headers,
                        end_stream,
                    } => {
                        let aborted = sid == stream_id && end_stream;
                        self.pending_events.push_back(OwnedEvent::Headers {
                            stream_id: sid,
                            headers,
                            end_stream,
                        });
                        if aborted {
                            return Ok(true);
                        }
                    }
                    Dispatched::Data {
                        stream_id: sid,
                        range,
                        end_stream,
                    } => {
                        self.pending_events.push_back(OwnedEvent::Data {
                            stream_id: sid,
                            payload: self.read_buf[range].to_vec(),
                            end_stream,
                        });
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

    fn take_buffered_frame(&mut self) -> Result<Option<(FrameHeader, Range<usize>)>, H2Error> {
        let Some(length) = self.peek_frame_length() else {
            return Ok(None);
        };
        let max_len = usize::try_from(LOCAL_MAX_FRAME_SIZE).unwrap_or(1 << 20);
        if length > max_len {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 frame length {length} exceeds advertised max {LOCAL_MAX_FRAME_SIZE}"
            )));
        }
        if self.read_end.saturating_sub(self.read_pos) < FRAME_HEADER_LEN + length {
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
        let end = start + length;
        self.read_pos = end;
        Ok(Some((header, start..end)))
    }

    fn compact_read_buf(&mut self) {
        if self.read_pos == self.read_end {
            self.read_pos = 0;
            self.read_end = 0;
        } else if self.read_pos > 0 {
            self.read_buf.copy_within(self.read_pos..self.read_end, 0);
            self.read_end -= self.read_pos;
            self.read_pos = 0;
        }
    }

    fn dispatch_frame(
        &mut self,
        header: &FrameHeader,
        range: Range<usize>,
        deadline: Deadline,
    ) -> Result<Dispatched, H2Error> {
        if self.pending_headers.is_some() && header.frame_type != FRAME_CONTINUATION {
            return Err(H2Error::Protocol(format!(
                "expected CONTINUATION frame, got frame type {}",
                header.frame_type
            )));
        }
        match header.frame_type {
            FRAME_DATA => self.handle_data(header, range, deadline),
            FRAME_HEADERS => self.handle_headers(header, range),
            FRAME_CONTINUATION => self.handle_continuation(header, range),
            FRAME_SETTINGS => self
                .handle_settings(header, range, deadline)
                .map(|()| Dispatched::None),
            FRAME_PING => self
                .handle_ping(header, range, deadline)
                .map(|()| Dispatched::None),
            FRAME_WINDOW_UPDATE => self
                .handle_window_update(header, range)
                .map(|()| Dispatched::None),
            FRAME_RST_STREAM => self
                .handle_rst_stream(header, range)
                .map(|()| Dispatched::None),
            FRAME_GOAWAY => self.handle_goaway(header, range),
            // RFC 9113 §4.1: unknown or extension frame types are ignored.
            _ => Ok(Dispatched::None),
        }
    }

    fn handle_data(
        &mut self,
        header: &FrameHeader,
        range: Range<usize>,
        deadline: Deadline,
    ) -> Result<Dispatched, H2Error> {
        if header.stream_id == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 DATA frame received on stream 0".to_owned(),
            ));
        }
        let end_stream = header.flags & FLAG_END_STREAM != 0;
        let data_range =
            strip_padding_range(&self.read_buf, range, header.flags & FLAG_PADDED != 0)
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
                    len +=
                        write_window_update_frame(&mut updates[len..], 0, self.conn_recv_consumed);
                    self.conn_recv_consumed = 0;
                }
                if send_stream {
                    len += write_window_update_frame(
                        &mut updates[len..],
                        header.stream_id,
                        self.stream_recv_consumed,
                    );
                    self.stream_recv_consumed = 0;
                }
                self.write_all(&updates[..len], deadline)?;
            }
        }
        if !is_active || (data_range.is_empty() && !end_stream) {
            return Ok(Dispatched::None);
        }
        Ok(Dispatched::Data {
            stream_id: header.stream_id,
            range: data_range,
            end_stream,
        })
    }

    fn decode_headers_event(
        &mut self,
        stream_id: u32,
        range: Range<usize>,
        end_stream: bool,
    ) -> Result<Dispatched, H2Error> {
        let headers = self
            .hpack
            .decode(&self.read_buf[range])
            .map_err(H2Error::Protocol)?;
        Ok(Dispatched::Headers {
            stream_id,
            headers,
            end_stream,
        })
    }

    fn handle_headers(
        &mut self,
        header: &FrameHeader,
        range: Range<usize>,
    ) -> Result<Dispatched, H2Error> {
        if header.stream_id == 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 HEADERS frame received on stream 0".to_owned(),
            ));
        }
        let unpadded = strip_padding_range(&self.read_buf, range, header.flags & FLAG_PADDED != 0)
            .map_err(H2Error::Protocol)?;
        let fragment = if header.flags & FLAG_PRIORITY != 0 {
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
        let end_stream = header.flags & FLAG_END_STREAM != 0;
        if header.flags & FLAG_END_HEADERS != 0 {
            return self.decode_headers_event(header.stream_id, fragment, end_stream);
        }
        self.pending_headers = Some(PendingHeaders {
            stream_id: header.stream_id,
            end_stream,
            block: self.read_buf[fragment].to_vec(),
        });
        Ok(Dispatched::None)
    }

    fn handle_continuation(
        &mut self,
        header: &FrameHeader,
        range: Range<usize>,
    ) -> Result<Dispatched, H2Error> {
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
        let payload = &self.read_buf[range];
        if pending.block.len().saturating_add(payload.len()) > MAX_HEADER_BLOCK_BYTES {
            return Err(H2Error::Protocol(format!(
                "HTTP/2 header block exceeds {MAX_HEADER_BLOCK_BYTES}-byte cap"
            )));
        }
        pending.block.extend_from_slice(payload);
        if header.flags & FLAG_END_HEADERS != 0 {
            let headers = self
                .hpack
                .decode(&pending.block)
                .map_err(H2Error::Protocol)?;
            return Ok(Dispatched::Headers {
                stream_id: pending.stream_id,
                headers,
                end_stream: pending.end_stream,
            });
        }
        self.pending_headers = Some(pending);
        Ok(Dispatched::None)
    }

    fn handle_settings(
        &mut self,
        header: &FrameHeader,
        range: Range<usize>,
        deadline: Deadline,
    ) -> Result<(), H2Error> {
        if header.stream_id != 0 {
            return Err(H2Error::Protocol(
                "HTTP/2 SETTINGS frame must use stream 0".to_owned(),
            ));
        }
        if header.flags & FLAG_ACK != 0 {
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
            let pair = &self.read_buf[cursor..cursor + 6];
            let id = u16::from_be_bytes([pair[0], pair[1]]);
            let val = u32::from_be_bytes([pair[2], pair[3], pair[4], pair[5]]);
            cursor += 6;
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
        range: Range<usize>,
        deadline: Deadline,
    ) -> Result<(), H2Error> {
        if header.stream_id != 0 || range.len() != 8 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 PING frame (must be 8 bytes on stream 0)".to_owned(),
            ));
        }
        if header.flags & FLAG_ACK != 0 {
            return Ok(());
        }
        let mut opaque = [0_u8; 8];
        opaque.copy_from_slice(&self.read_buf[range]);
        self.write_frame(FRAME_PING, FLAG_ACK, 0, &opaque, deadline)
    }

    fn handle_window_update(
        &mut self,
        header: &FrameHeader,
        range: Range<usize>,
    ) -> Result<(), H2Error> {
        if range.len() != 4 {
            return Err(H2Error::Protocol(
                "HTTP/2 WINDOW_UPDATE payload must be 4 bytes".to_owned(),
            ));
        }
        let payload = &self.read_buf[range];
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

    fn handle_rst_stream(&self, header: &FrameHeader, range: Range<usize>) -> Result<(), H2Error> {
        if header.stream_id == 0 || range.len() != 4 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 RST_STREAM frame".to_owned(),
            ));
        }
        let payload = &self.read_buf[range];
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
        range: Range<usize>,
    ) -> Result<Dispatched, H2Error> {
        if header.stream_id != 0 || range.len() < 8 {
            return Err(H2Error::Protocol(
                "malformed HTTP/2 GOAWAY frame".to_owned(),
            ));
        }
        let payload = &self.read_buf[range];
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
            return Ok(Dispatched::None);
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
        deadline: Deadline,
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

    fn write_all(&mut self, mut buf: &[u8], deadline: Deadline) -> Result<(), H2Error> {
        while !buf.is_empty() {
            if deadline.remaining().is_none() {
                return Err(H2Error::TimedOut);
            }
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

fn poll_single(fd: &UnixStream, events: PollFlags, deadline: Deadline) -> Result<(), H2Error> {
    let mut polled = [PollFd::new(fd, events)];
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
