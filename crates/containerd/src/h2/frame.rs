//! HTTP/2 wire constants, error types, and frame header encoding helpers (RFC 9113).

use std::ops::Range;
use std::{fmt, io};

// RFC 9113 §3.4, §4.1, §6: connection preface, frame types/flags, settings, and limits.
pub(super) const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
pub(super) const FRAME_HEADER_LEN: usize = 9;

pub(super) const FRAME_DATA: u8 = 0x0;
pub(super) const FRAME_HEADERS: u8 = 0x1;
pub(super) const FRAME_RST_STREAM: u8 = 0x3;
pub(super) const FRAME_SETTINGS: u8 = 0x4;
pub(super) const FRAME_PING: u8 = 0x6;
pub(super) const FRAME_GOAWAY: u8 = 0x7;
pub(super) const FRAME_WINDOW_UPDATE: u8 = 0x8;
pub(super) const FRAME_CONTINUATION: u8 = 0x9;

pub(super) const FLAG_END_STREAM: u8 = 0x01;
pub(super) const FLAG_ACK: u8 = 0x01;
pub(super) const FLAG_END_HEADERS: u8 = 0x04;
pub(super) const FLAG_PADDED: u8 = 0x08;
pub(super) const FLAG_PRIORITY: u8 = 0x20;

pub(super) const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
pub(super) const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
pub(super) const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;

pub(super) const DEFAULT_WINDOW_SIZE: u32 = 65_535;
pub(super) const DEFAULT_MAX_FRAME_SIZE: usize = 16_384;
pub(super) const MAX_SPEC_FRAME_SIZE: u32 = 16_777_215;
pub(super) const MAX_FLOW_WINDOW: i64 = 0x7fff_ffff;
pub(super) const MAX_STREAM_ID: u32 = 0x7fff_ffff;

pub(super) struct FrameHeader {
    pub(super) length: usize,
    pub(super) frame_type: u8,
    pub(super) flags: u8,
    pub(super) stream_id: u32,
}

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

pub(super) fn strip_padding_range(
    buf: &[u8],
    range: Range<usize>,
    padded: bool,
) -> Result<Range<usize>, String> {
    if !padded {
        return Ok(range);
    }
    let payload = &buf[range.clone()];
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
    Ok(range.start + 1..range.end - pad_len)
}

pub(super) fn append_frame_header(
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

pub(super) fn append_settings_frame(out: &mut Vec<u8>, settings: &[(u16, u32)]) {
    append_frame_header(out, settings.len() * 6, FRAME_SETTINGS, 0, 0);
    for &(id, val) in settings {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&val.to_be_bytes());
    }
}

pub(super) fn append_window_update_frame(out: &mut Vec<u8>, stream_id: u32, increment: u32) {
    append_frame_header(out, 4, FRAME_WINDOW_UPDATE, 0, stream_id);
    out.extend_from_slice(&(increment & 0x7fff_ffff).to_be_bytes());
}

pub(super) fn write_window_update_frame(dst: &mut [u8], stream_id: u32, increment: u32) -> usize {
    dst[0..3].copy_from_slice(&[0, 0, 4]);
    dst[3] = FRAME_WINDOW_UPDATE;
    dst[4] = 0;
    dst[5..9].copy_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    dst[9..13].copy_from_slice(&(increment & 0x7fff_ffff).to_be_bytes());
    13
}
