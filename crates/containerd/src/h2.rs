//! Single-active-stream HTTP/2 client
//! ([RFC 9113](https://www.rfc-editor.org/rfc/rfc9113.html)).

mod frame;
pub mod simulation;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) mod unix;

use std::io;
use std::ops::Range;
use std::time::Duration;

pub(crate) use frame::H2Error;
use frame::{Flags, FrameHeader, FrameType, SettingId};
use stdx::reactor::Interest;

use crate::hpack;

/// Reads and writes return `WouldBlock` until the stream can make progress.
/// Each wait and timeout header uses the same clock as the call's deadline.
pub(crate) trait Stream: io::Read + io::Write {
    type Deadline: Copy;

    fn remaining(&self, deadline: Self::Deadline) -> Option<Duration>;
    fn wait(&mut self, interest: Interest, left: Duration) -> Result<(), H2Error>;
}

// Advertised local HTTP/2 settings: no dynamic HPACK table, 4 MiB recv window, 1 MiB frames.
const LOCAL_HEADER_TABLE_SIZE: u32 = 0;
const LOCAL_WINDOW_SIZE: u32 = 4 << 20;
const LOCAL_MAX_FRAME_SIZE: u32 = 1 << 20;
const WINDOW_UPDATE_THRESHOLD: u32 = 64 * 1024;
const _: () = assert!(LOCAL_WINDOW_SIZE > frame::DEFAULT_WINDOW_SIZE);
const _: () = assert!(LOCAL_MAX_FRAME_SIZE <= frame::MAX_SPEC_FRAME_SIZE);
const _: () =
    assert!(WINDOW_UPDATE_THRESHOLD > 0 && WINDOW_UPDATE_THRESHOLD <= LOCAL_WINDOW_SIZE / 2);

// Upper bound on a reassembled HEADERS + CONTINUATION fragment block.
const MAX_HEADER_BLOCK_BYTES: usize = 64 * 1024;

// Per-call read cap so one noisy socket cannot starve another in a multi-fd poll loop, while
// keeping `ReadBuf` below glibc's 128 KiB `mmap` threshold on normal frames.
const INITIAL_READ_BUF: usize = 8 * 1024;
const READ_BATCH_LIMIT: usize = 64 * 1024;
const MAX_READ_BUF: usize = frame::HEADER_LEN + LOCAL_MAX_FRAME_SIZE as usize;
const _: () = assert!(INITIAL_READ_BUF <= READ_BATCH_LIMIT && READ_BATCH_LIMIT <= MAX_READ_BUF);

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

pub(crate) enum Input<'a> {
    Event(StreamEvent<&'a [u8]>),
    Again,
    Blocked,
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

    fn read_once(&mut self, stream: &mut impl io::Read, limit: usize) -> io::Result<usize> {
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
        let max_read = limit.min(self.buf.len() - self.end);
        let n = stream.read(&mut self.buf[self.end..self.end + max_read])?;
        self.end += n;
        Ok(n)
    }

    fn fill(&mut self, stream: &mut impl io::Read) -> Result<ReadProgress, H2Error> {
        self.compact();
        let mut total = 0_usize;
        while total < READ_BATCH_LIMIT && self.end < MAX_READ_BUF {
            match self.read_once(stream, READ_BATCH_LIMIT - total) {
                Ok(0) => {
                    return Ok(if total > 0 {
                        ReadProgress::Data
                    } else {
                        ReadProgress::Eof
                    });
                }
                Ok(n) => total += n,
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

pub(crate) struct H2Conn<S> {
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
    #[cfg(all(target_os = "linux", feature = "live"))]
    pending_events: std::collections::VecDeque<StreamEvent<Vec<u8>>>,
    output: Vec<u8>,
    written: usize,
}

impl<S: io::Read + io::Write> H2Conn<S> {
    pub(crate) fn new(stream: S) -> Self {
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
        Self {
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
            #[cfg(all(target_os = "linux", feature = "live"))]
            pending_events: std::collections::VecDeque::new(),
            output: preface,
            written: 0,
        }
    }

    pub(crate) fn queue_headers(&mut self, header_block: &[u8]) -> Result<u32, H2Error> {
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
            self.queue_frame(kind, flags, stream_id, chunk)?;
            first = false;
            if is_last {
                break;
            }
        }
        Ok(stream_id)
    }

    /// Reserve the flow window for a single frame. Zero means a `WINDOW_UPDATE` is needed.
    pub(crate) fn queue_data(
        &mut self,
        stream_id: u32,
        data: &[u8],
        end_stream: bool,
    ) -> Result<usize, H2Error> {
        let length = data
            .len()
            .min(self.peer_max_frame_size)
            .min(usize::try_from(self.peer_conn_window).unwrap_or(0))
            .min(usize::try_from(self.peer_stream_window).unwrap_or(0));
        if length == 0 {
            return Ok(0);
        }
        let flags = if length == data.len() && end_stream {
            Flags::END_STREAM
        } else {
            Flags::NONE
        };
        self.queue_frame(FrameType::Data, flags, stream_id, &data[..length])?;
        let sent = i64::try_from(length).unwrap_or(i64::MAX);
        self.peer_conn_window -= sent;
        self.peer_stream_window -= sent;
        Ok(length)
    }

    pub(crate) fn finish_stream(&mut self, stream_id: u32) {
        if self.active_stream_id == Some(stream_id) {
            self.active_stream_id = None;
        }
    }

    pub(crate) fn receive(&mut self) -> Result<Input<'_>, H2Error> {
        if let Some((header, range)) = self.read.take_frame()? {
            let Some(event) = self.dispatch_frame(header, range)? else {
                return Ok(Input::Again);
            };
            return Ok(Input::Event(
                event.map_payload(|range| self.read.slice(range)),
            ));
        }
        self.read.compact();
        match self.read.read_once(&mut self.stream, READ_BATCH_LIMIT) {
            Ok(0) => Err(H2Error::Closed(
                "peer closed HTTP/2 connection before stream ended".to_owned(),
            )),
            Ok(_) => Ok(Input::Again),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Input::Blocked),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(Input::Again),
            Err(e) => Err(H2Error::Io(e)),
        }
    }

    fn dispatch_frame(
        &mut self,
        header: FrameHeader,
        range: Range<usize>,
    ) -> Result<Option<StreamEvent<Range<usize>>>, H2Error> {
        if self.pending_headers.is_some() && header.kind != FrameType::Continuation {
            return Err(H2Error::Protocol(format!(
                "expected CONTINUATION frame, got frame type {}",
                header.kind.to_u8()
            )));
        }
        match header.kind {
            FrameType::Data => self.handle_data(header, range),
            FrameType::Headers => self.handle_headers(header, range),
            FrameType::Continuation => self.handle_continuation(header, range),
            FrameType::Settings => self.handle_settings(header, range).map(|()| None),
            FrameType::Ping => self.handle_ping(header, range).map(|()| None),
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
                self.output.extend_from_slice(&updates[..len]);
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

    fn handle_settings(&mut self, header: FrameHeader, range: Range<usize>) -> Result<(), H2Error> {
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
        self.queue_frame(FrameType::Settings, Flags::ACK, 0, &[])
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

    fn handle_ping(&mut self, header: FrameHeader, range: Range<usize>) -> Result<(), H2Error> {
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
        self.queue_frame(FrameType::Ping, Flags::ACK, 0, &opaque)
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

    fn queue_frame(
        &mut self,
        kind: FrameType,
        flags: Flags,
        stream_id: u32,
        payload: &[u8],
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
        self.output.extend_from_slice(&header);
        self.output.extend_from_slice(payload);
        Ok(())
    }

    // Never finish a partial request on a later call. A failed stream
    // stays active and prevents opening another on this connection.
    pub(crate) fn discard_output(&mut self) {
        if self.active_stream_id.is_some() {
            self.output.clear();
            self.written = 0;
        }
    }

    pub(crate) fn has_output(&self) -> bool {
        !self.output.is_empty()
    }

    /// Write once and return false only if the socket needs a writability notification.
    pub(crate) fn try_flush(&mut self) -> Result<bool, H2Error> {
        match self.stream.write(&self.output[self.written..]) {
            Ok(0) => Err(H2Error::Closed(
                "peer closed HTTP/2 connection during write".to_owned(),
            )),
            Ok(n) => {
                self.written += n;
                if self.written == self.output.len() {
                    self.output.clear();
                    self.written = 0;
                }
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(err) => Err(H2Error::Io(err)),
        }
    }
}

impl<S: Stream> H2Conn<S> {
    pub(crate) fn remaining(&self, deadline: S::Deadline) -> Result<Duration, H2Error> {
        self.stream.remaining(deadline).ok_or(H2Error::TimedOut)
    }

    pub(crate) fn wait(
        &mut self,
        interest: Interest,
        deadline: S::Deadline,
        interrupted: Option<&dyn Fn() -> bool>,
    ) -> Result<(), H2Error> {
        let mut left = self.remaining(deadline)?;
        // A signal can arrive just before poll. Wake the caller to recheck it.
        if interrupted.is_some() {
            left = left.min(stdx::time::SIGNAL_CHECK);
        }
        self.stream.wait(interest, left)
    }

    pub(crate) fn flush(
        &mut self,
        deadline: S::Deadline,
        interrupted: Option<&dyn Fn() -> bool>,
    ) -> Result<(), H2Error> {
        while self.has_output() {
            if interrupted.is_some_and(|stop| stop()) {
                return Err(H2Error::Interrupted);
            }
            self.remaining(deadline)?;
            if !self.try_flush()? {
                self.wait(Interest::Write, deadline, interrupted)?;
            }
        }
        Ok(())
    }
}
