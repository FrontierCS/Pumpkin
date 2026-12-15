//! HTTP/2 wire types, bitflags, errors, and frame header codecs
//! ([RFC 9113](https://www.rfc-editor.org/rfc/rfc9113.html#section-4.1)).

use std::ops::Range;
use std::{fmt, io};

pub(super) const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
pub(super) const HEADER_LEN: usize = 9;
pub(super) const DEFAULT_WINDOW_SIZE: u32 = 65_535;
pub(super) const DEFAULT_MAX_FRAME_SIZE: usize = 16_384;
pub(super) const MAX_SPEC_FRAME_SIZE: u32 = 16_777_215;
pub(super) const MAX_FLOW_WINDOW: i64 = 0x7fff_ffff;
pub(super) const MAX_STREAM_ID: u32 = 0x7fff_ffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameType {
    Data,
    Headers,
    RstStream,
    Settings,
    Ping,
    GoAway,
    WindowUpdate,
    Continuation,
    Unknown(u8),
}

impl FrameType {
    pub(super) const fn from_u8(raw: u8) -> Self {
        match raw {
            0x0 => Self::Data,
            0x1 => Self::Headers,
            0x3 => Self::RstStream,
            0x4 => Self::Settings,
            0x6 => Self::Ping,
            0x7 => Self::GoAway,
            0x8 => Self::WindowUpdate,
            0x9 => Self::Continuation,
            other => Self::Unknown(other),
        }
    }

    pub(super) const fn to_u8(self) -> u8 {
        match self {
            Self::Data => 0x0,
            Self::Headers => 0x1,
            Self::RstStream => 0x3,
            Self::Settings => 0x4,
            Self::Ping => 0x6,
            Self::GoAway => 0x7,
            Self::WindowUpdate => 0x8,
            Self::Continuation => 0x9,
            Self::Unknown(raw) => raw,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Flags(u8);

impl Flags {
    pub(super) const NONE: Self = Self(0);
    pub(super) const END_STREAM: Self = Self(0x01);
    pub(super) const ACK: Self = Self(0x01);
    pub(super) const END_HEADERS: Self = Self(0x04);
    pub(super) const TRAILERS: Self = Self(Self::END_HEADERS.0 | Self::END_STREAM.0);
    const PADDED: u8 = 0x08;
    const PRIORITY: u8 = 0x20;

    pub(super) const fn is_end_stream(self) -> bool {
        self.0 & Self::END_STREAM.0 != 0
    }

    pub(super) const fn is_ack(self) -> bool {
        self.0 & Self::ACK.0 != 0
    }

    pub(super) const fn is_end_headers(self) -> bool {
        self.0 & Self::END_HEADERS.0 != 0
    }

    pub(super) const fn is_padded(self) -> bool {
        self.0 & Self::PADDED != 0
    }

    pub(super) const fn is_priority(self) -> bool {
        self.0 & Self::PRIORITY != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingId {
    HeaderTableSize,
    InitialWindowSize,
    MaxFrameSize,
    Unknown(u16),
}

impl SettingId {
    pub(super) const fn from_u16(raw: u16) -> Self {
        match raw {
            0x1 => Self::HeaderTableSize,
            0x4 => Self::InitialWindowSize,
            0x5 => Self::MaxFrameSize,
            other => Self::Unknown(other),
        }
    }

    pub(super) const fn to_u16(self) -> u16 {
        match self {
            Self::HeaderTableSize => 0x1,
            Self::InitialWindowSize => 0x4,
            Self::MaxFrameSize => 0x5,
            Self::Unknown(raw) => raw,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameHeader {
    pub(super) length: usize,
    pub(super) kind: FrameType,
    pub(super) flags: Flags,
    pub(super) stream_id: u32,
}

impl FrameHeader {
    pub(super) fn peek_length(bytes: &[u8]) -> Option<usize> {
        if bytes.len() < HEADER_LEN {
            return None;
        }
        Some((usize::from(bytes[0]) << 16) | (usize::from(bytes[1]) << 8) | usize::from(bytes[2]))
    }

    pub(super) fn parse(bytes: &[u8]) -> Self {
        let length =
            (usize::from(bytes[0]) << 16) | (usize::from(bytes[1]) << 8) | usize::from(bytes[2]);
        Self {
            length,
            kind: FrameType::from_u8(bytes[3]),
            flags: Flags(bytes[4]),
            stream_id: u32::from_be_bytes([bytes[5] & 0x7f, bytes[6], bytes[7], bytes[8]]),
        }
    }

    pub(super) fn encode(self) -> [u8; HEADER_LEN] {
        let len = u32::try_from(self.length).unwrap_or(0).to_be_bytes();
        let sid = (self.stream_id & 0x7fff_ffff).to_be_bytes();
        [
            len[1],
            len[2],
            len[3],
            self.kind.to_u8(),
            self.flags.0,
            sid[0],
            sid[1],
            sid[2],
            sid[3],
        ]
    }
}

#[derive(Debug)]
pub(crate) enum H2Error {
    Io(io::Error),
    TimedOut,
    Interrupted,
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
            Self::Interrupted => f.write_str("HTTP/2 operation interrupted"),
            Self::TimedOut => write!(f, "HTTP/2 operation timed out"),
            Self::Closed(msg) | Self::Protocol(msg) => f.write_str(msg),
            Self::RstStream { stream_id, code } => write!(
                f,
                "HTTP/2 stream {stream_id} reset with {} (code {code})",
                error_name(*code)
            ),
            Self::GoAway {
                last_stream_id,
                code,
                debug,
            } => {
                write!(
                    f,
                    "HTTP/2 GOAWAY (last_stream_id={last_stream_id}, {} (code {code}))",
                    error_name(*code)
                )?;
                if !debug.is_empty() {
                    write!(f, ": {debug}")?;
                }
                Ok(())
            }
        }
    }
}

fn error_name(code: u32) -> &'static str {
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
    flags: Flags,
) -> Result<Range<usize>, String> {
    if !flags.is_padded() {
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

pub(super) fn append_settings(out: &mut Vec<u8>, settings: &[(SettingId, u32)]) {
    let header = FrameHeader {
        length: settings.len() * 6,
        kind: FrameType::Settings,
        flags: Flags::NONE,
        stream_id: 0,
    };
    out.extend_from_slice(&header.encode());
    for &(id, val) in settings {
        out.extend_from_slice(&id.to_u16().to_be_bytes());
        out.extend_from_slice(&val.to_be_bytes());
    }
}

pub(super) fn encode_window_update(stream_id: u32, increment: u32) -> [u8; 13] {
    let header = FrameHeader {
        length: 4,
        kind: FrameType::WindowUpdate,
        flags: Flags::NONE,
        stream_id,
    }
    .encode();
    let inc = (increment & 0x7fff_ffff).to_be_bytes();
    [
        header[0], header[1], header[2], header[3], header[4], header[5], header[6], header[7],
        header[8], inc[0], inc[1], inc[2], inc[3],
    ]
}
