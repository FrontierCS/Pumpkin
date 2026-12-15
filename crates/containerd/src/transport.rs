//! gRPC transport over [`crate::h2::H2Conn`].

use std::fmt;
use std::time::Duration;

use prost::Message;

use crate::h2::{H2Conn, H2Error, Stream, StreamEvent};

mod exchange;
#[cfg(all(target_os = "linux", feature = "live"))]
pub(crate) mod unix;
pub(crate) use exchange::{Connection, Step};

// Matches containerd's default 16 MiB gRPC message size limit:
// https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/defaults/defaults.go#L20-L25
pub(crate) const MAX_DECODING_BYTES: usize = 16 << 20;

pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn parse_namespace(namespace: &str) -> Result<String, String> {
    if namespace.is_empty() {
        return Err("the containerd namespace is empty: name a non-empty namespace".to_owned());
    }
    if let Some(byte) = namespace.bytes().find(|&b| !(0x20..=0x7e).contains(&b)) {
        return Err(format!(
            "containerd namespace `{}` is not valid ASCII gRPC metadata (invalid byte 0x{byte:02x})",
            namespace.escape_debug()
        ));
    }
    Ok(namespace.to_owned())
}

// https://github.com/grpc/grpc/blob/785ff9afd6410c535a44690e7cca1f81228d8851/doc/statuscodes.md#L6-L24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrpcCode {
    Ok,
    Cancelled,
    Unknown,
    InvalidArgument,
    DeadlineExceeded,
    NotFound,
    AlreadyExists,
    PermissionDenied,
    ResourceExhausted,
    FailedPrecondition,
    Aborted,
    OutOfRange,
    Unimplemented,
    Internal,
    Unavailable,
    DataLoss,
    Unauthenticated,
    Other(u32),
}

impl GrpcCode {
    fn from_u32(code: u32) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::Cancelled,
            2 => Self::Unknown,
            3 => Self::InvalidArgument,
            4 => Self::DeadlineExceeded,
            5 => Self::NotFound,
            6 => Self::AlreadyExists,
            7 => Self::PermissionDenied,
            8 => Self::ResourceExhausted,
            9 => Self::FailedPrecondition,
            10 => Self::Aborted,
            11 => Self::OutOfRange,
            12 => Self::Unimplemented,
            13 => Self::Internal,
            14 => Self::Unavailable,
            15 => Self::DataLoss,
            16 => Self::Unauthenticated,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for GrpcCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok => f.write_str("Ok"),
            Self::Cancelled => f.write_str("Cancelled"),
            Self::Unknown => f.write_str("Unknown"),
            Self::InvalidArgument => f.write_str("InvalidArgument"),
            Self::DeadlineExceeded => f.write_str("DeadlineExceeded"),
            Self::NotFound => f.write_str("NotFound"),
            Self::AlreadyExists => f.write_str("AlreadyExists"),
            Self::PermissionDenied => f.write_str("PermissionDenied"),
            Self::ResourceExhausted => f.write_str("ResourceExhausted"),
            Self::FailedPrecondition => f.write_str("FailedPrecondition"),
            Self::Aborted => f.write_str("Aborted"),
            Self::OutOfRange => f.write_str("OutOfRange"),
            Self::Unimplemented => f.write_str("Unimplemented"),
            Self::Internal => f.write_str("Internal"),
            Self::Unavailable => f.write_str("Unavailable"),
            Self::DataLoss => f.write_str("DataLoss"),
            Self::Unauthenticated => f.write_str("Unauthenticated"),
            Self::Other(code) => write!(f, "Code({code})"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GrpcStatus {
    pub(crate) received: bool,
    pub(crate) code: GrpcCode,
    pub(crate) message: String,
}

#[derive(Debug)]
pub(crate) enum GrpcError {
    Interrupted,
    Status(GrpcStatus),
    Transport(String),
}

impl GrpcError {
    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(crate) fn waiting(&self, action: &str) -> stdx::WaitError {
        match self {
            Self::Interrupted => stdx::WaitError::Interrupted,
            _ => stdx::WaitError::Failed(format_status(action, self)),
        }
    }

    pub(crate) fn code(&self) -> Option<GrpcCode> {
        match self {
            Self::Status(status) => Some(status.code),
            Self::Interrupted | Self::Transport(_) => None,
        }
    }
}

impl From<H2Error> for GrpcError {
    fn from(error: H2Error) -> Self {
        match error {
            H2Error::Interrupted => Self::Interrupted,
            H2Error::TimedOut => Self::Status(GrpcStatus {
                received: false,
                code: GrpcCode::DeadlineExceeded,
                message: "request timed out".to_owned(),
            }),
            other => Self::Transport(other.to_string()),
        }
    }
}

pub(crate) fn format_status(action: &str, error: &GrpcError) -> String {
    match error {
        GrpcError::Interrupted => format!("{action} interrupted"),
        GrpcError::Status(status) if status.message.is_empty() => {
            format!("{action} failed ({})", status.code)
        }
        GrpcError::Status(status) => {
            format!("{action} failed ({}): {}", status.code, status.message)
        }
        GrpcError::Transport(message) => format!("{action} failed: {message}"),
    }
}

// Stack-local HTTP/2 session reused across sequential RPCs within one `Client` call so `Client`
// stays lock-free with no cross-call reconnect state.
pub(crate) struct Session<'a, S> {
    conn: H2Conn<S>,
    namespace: &'a str,
    interrupted: Option<&'a dyn Fn() -> bool>,
}

impl<'a, S: Stream> Session<'a, S> {
    pub(crate) fn open(
        stream: S,
        namespace: &'a str,
        deadline: S::Deadline,
        interrupted: Option<&'a dyn Fn() -> bool>,
    ) -> Result<Self, H2Error> {
        let mut conn = H2Conn::new(stream);
        conn.flush(deadline, interrupted)?;
        Ok(Self {
            conn,
            namespace,
            interrupted,
        })
    }
}

// Length-Prefixed-Message framing (1-byte compression flag + 4-byte big-endian length):
// https://github.com/grpc/grpc/blob/785ff9afd6410c535a44690e7cca1f81228d8851/doc/PROTOCOL-HTTP2.md#L95-L98
pub(crate) fn encode_grpc_message<M: Message>(msg: &M) -> Result<Vec<u8>, GrpcError> {
    let len = msg.encoded_len();
    let len_u32 = u32::try_from(len)
        .map_err(|_| GrpcError::Transport(format!("gRPC request size {len} exceeds u32::MAX")))?;
    let mut out = Vec::with_capacity(5 + len);
    out.push(0);
    out.extend_from_slice(&len_u32.to_be_bytes());
    msg.encode(&mut out)
        .map_err(|err| GrpcError::Transport(format!("encoding protobuf request failed: {err}")))?;
    Ok(out)
}

struct GrpcFrameDecoder {
    buf: Vec<u8>,
    offset: usize,
    max_bytes: usize,
}

impl GrpcFrameDecoder {
    fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            offset: 0,
            max_bytes,
        }
    }

    fn push_with(
        &mut self,
        data: &[u8],
        mut on_message: impl FnMut(&[u8]) -> Result<(), GrpcError>,
    ) -> Result<(), GrpcError> {
        if self.buf.is_empty() {
            let consumed = decode_grpc_frames(data, self.max_bytes, &mut on_message)?;
            if consumed < data.len() {
                self.buf.extend_from_slice(&data[consumed..]);
            }
            return Ok(());
        }
        self.buf.extend_from_slice(data);
        let consumed =
            decode_grpc_frames(&self.buf[self.offset..], self.max_bytes, &mut on_message)?;
        self.offset += consumed;
        if self.offset == self.buf.len() {
            self.buf.clear();
            self.offset = 0;
        } else if self.offset >= 4096 {
            self.buf.drain(..self.offset);
            self.offset = 0;
        }
        Ok(())
    }

    fn has_trailing_bytes(&self) -> bool {
        self.offset < self.buf.len()
    }
}

pub(crate) fn decode_grpc_frames<'a>(
    bytes: &'a [u8],
    max_bytes: usize,
    on_message: &mut impl FnMut(&'a [u8]) -> Result<(), GrpcError>,
) -> Result<usize, GrpcError> {
    let mut offset = 0;
    while bytes.len().saturating_sub(offset) >= 5 {
        let compressed = bytes[offset];
        if compressed != 0 {
            return Err(GrpcError::Transport(format!(
                "unsupported gRPC message compression flag {compressed}"
            )));
        }
        let len = usize::try_from(u32::from_be_bytes([
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
        ]))
        .unwrap_or(usize::MAX);
        if len > max_bytes {
            return Err(GrpcError::Transport(format!(
                "gRPC message length {len} exceeds {max_bytes}-byte limit"
            )));
        }
        if bytes.len().saturating_sub(offset + 5) < len {
            break;
        }
        let start = offset + 5;
        on_message(&bytes[start..start + len])?;
        offset = start + len;
    }
    Ok(offset)
}

struct GrpcStreamState {
    initial_headers_seen: bool,
    http_status: Option<u16>,
    grpc_status: Option<GrpcStatus>,
    ended: bool,
    decoder: GrpcFrameDecoder,
}

impl GrpcStreamState {
    fn new(max_bytes: usize) -> Self {
        Self {
            initial_headers_seen: false,
            http_status: None,
            grpc_status: None,
            ended: false,
            decoder: GrpcFrameDecoder::new(max_bytes),
        }
    }

    fn feed_event_with(
        &mut self,
        expected_stream: u32,
        event: StreamEvent<&[u8]>,
        on_message: impl FnMut(&[u8]) -> Result<(), GrpcError>,
    ) -> Result<(), GrpcError> {
        match event {
            StreamEvent::Headers {
                stream_id,
                headers,
                end_stream,
            } => {
                if stream_id != expected_stream {
                    return Ok(());
                }
                self.apply_headers(&headers, end_stream)
            }
            StreamEvent::Data {
                stream_id,
                payload,
                end_stream,
            } => {
                if stream_id != expected_stream {
                    return Ok(());
                }
                // Non-200 HTTP responses may carry plain text or HTML bodies; skip gRPC framing so
                // `finish_status` maps `:status` per the gRPC over HTTP/2 specification.
                if self.http_status.is_none_or(|code| code == 200) {
                    self.decoder.push_with(payload, on_message)?;
                }
                if end_stream {
                    self.ended = true;
                }
                Ok(())
            }
        }
    }

    fn apply_headers(
        &mut self,
        headers: &[(String, String)],
        end_stream: bool,
    ) -> Result<(), GrpcError> {
        if !self.initial_headers_seen {
            self.initial_headers_seen = true;
            for (name, value) in headers {
                if name == ":status" {
                    self.http_status = value.parse::<u16>().ok();
                } else if name == "grpc-encoding" && !value.is_empty() && value != "identity" {
                    return Err(GrpcError::Transport(format!(
                        "unsupported response grpc-encoding `{value}`"
                    )));
                }
            }
        }
        if let Some(status) = extract_grpc_status(headers)? {
            self.grpc_status = Some(status);
        }
        if end_stream {
            self.ended = true;
        }
        Ok(())
    }

    fn finish_status(&self) -> Result<(), GrpcError> {
        if let Some(status) = &self.grpc_status {
            if status.code == GrpcCode::Ok {
                if self.decoder.has_trailing_bytes() {
                    return Err(GrpcError::Transport(
                        "truncated gRPC message bytes at end of stream".to_owned(),
                    ));
                }
                return Ok(());
            }
            return Err(GrpcError::Status(status.clone()));
        }
        if let Some(http_code) = self.http_status.filter(|&code| code != 200) {
            return Err(GrpcError::Status(GrpcStatus {
                received: false,
                code: http_status_to_grpc(http_code),
                message: format!("HTTP status {http_code} without grpc-status trailer"),
            }));
        }
        Err(GrpcError::Transport(
            "gRPC stream ended without grpc-status trailer".to_owned(),
        ))
    }
}

fn extract_grpc_status(headers: &[(String, String)]) -> Result<Option<GrpcStatus>, GrpcError> {
    let mut code: Option<GrpcCode> = None;
    let mut raw_message: Option<&str> = None;
    for (name, value) in headers {
        if name == "grpc-status" {
            let parsed = value.trim().parse::<u32>().map_err(|_| {
                GrpcError::Transport(format!("invalid grpc-status header `{value}`"))
            })?;
            code = Some(GrpcCode::from_u32(parsed));
        } else if name == "grpc-message" {
            raw_message = Some(value.as_str());
        }
    }
    Ok(code.map(|code| GrpcStatus {
        received: true,
        code,
        message: raw_message
            .map(percent_decode_grpc_message)
            .unwrap_or_default(),
    }))
}

// https://github.com/grpc/grpc/blob/785ff9afd6410c535a44690e7cca1f81228d8851/doc/http-grpc-status-mapping.md#L14-L24
fn http_status_to_grpc(status: u16) -> GrpcCode {
    match status {
        400 => GrpcCode::Internal,
        401 => GrpcCode::Unauthenticated,
        403 => GrpcCode::PermissionDenied,
        404 => GrpcCode::Unimplemented,
        429 | 502 | 503 | 504 => GrpcCode::Unavailable,
        _ => GrpcCode::Unknown,
    }
}

/// Percent-decodes `grpc-message` per the gRPC over HTTP/2 specification, leaving malformed
/// `%` sequences literal just as `grpc-go` does:
/// <https://github.com/grpc/grpc-go/blob/cbf30c41309983ce66c6a81abe569a75fd2b9dcd/internal/transport/http_util.go#L267-L298>.
fn percent_decode_grpc_message(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return input.to_owned();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
