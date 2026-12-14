//! The HTTP/1.1 endpoint used by model clients inside a sandbox.

use std::fmt::{Display, Write as _};

use schema::frame::MAX_MESSAGE_BYTES;
use schema::sandbox::{FromSandbox, MAX_MODEL_REQUEST_BYTES, MAX_MODEL_REQUESTS_IN_FLIGHT};

// As JSON, a head grows to at most ten thirds of its size, from its shortest header line, three
// bytes, which becomes `["a",""],`; and a head holds no control characters but tabs, which
// escape to two. So a request's opening stays within a frame's message.
const MAX_HEAD_BYTES: usize = 16 * 1024;

const _: () = assert!(MAX_HEAD_BYTES * 10 / 3 + 1024 <= MAX_MESSAGE_BYTES);

// The response fields that frame a message or concern its connection, which `sandboxd` writes
// itself, so it drops any that the session's owner sends.
const FRAMING: [&str; 5] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "trailer",
    "upgrade",
];

#[derive(Default)]
pub(crate) struct Input {
    head: Vec<u8>,
    start: usize,
    body: Option<Body>,
}

struct Body {
    head: Head,
    length: usize,
    bytes: Vec<u8>,
}

pub(crate) struct Request {
    head: Head,
    body: Vec<u8>,
}

pub(crate) struct Refusal {
    status: u16,
    message: String,
    to_head: bool,
}

impl Input {
    pub(crate) fn push(&mut self, mut bytes: &[u8]) -> Result<Option<Request>, Refusal> {
        if self.body.is_none() {
            while let Some((&byte, rest)) = bytes.split_first() {
                bytes = rest;
                self.head.push(byte);
                if byte == b'\n' {
                    if matches!(&self.head[self.start..], b"\r\n" | b"\n") {
                        let head = parse_head(&self.head)?;
                        let length = body_length(&head.headers, head.method == "HEAD")?;
                        self.body = Some(Body {
                            head,
                            length: usize::try_from(length).unwrap_or(usize::MAX),
                            bytes: Vec::new(),
                        });
                        break;
                    }
                    self.start = self.head.len();
                }
                if self.head.len() == MAX_HEAD_BYTES {
                    return Err(Refusal {
                        status: 431,
                        message: format!(
                            "the request's head holds more than {MAX_HEAD_BYTES} bytes: send at most that"
                        ),
                        to_head: false,
                    });
                }
            }
        }
        if let Some(body) = &mut self.body {
            let count = bytes.len().min(body.length - body.bytes.len());
            body.bytes.extend_from_slice(&bytes[..count]);
            if body.bytes.len() == body.length
                && let Some(body) = self.body.take()
            {
                return Ok(Some(Request {
                    head: body.head,
                    body: body.bytes,
                }));
            }
        }
        Ok(None)
    }
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

fn parse_head(head: &[u8]) -> Result<Head, Refusal> {
    // A head that isn't text, or opens with no request line, is refused before its method is
    // parsed.
    let malformed = |message: String| Refusal {
        status: 400,
        message,
        to_head: false,
    };
    // No control characters but tabs, so that JSON escapes none with more than two bytes.
    let head = std::str::from_utf8(head)
        .ok()
        .filter(|head| !head.contains(|c: char| c.is_control() && !"\t\r\n".contains(c)))
        .ok_or("the request's head is not text: send UTF-8 without control characters")
        .map_err(|message| malformed(message.to_owned()))?;
    let mut lines = head.lines();
    let line = lines.next().unwrap_or_default();
    let not_a_request_line = || {
        malformed(format!(
            "`{}` is not a request line: send `<method> <target> HTTP/1.1`",
            line.escape_debug()
        ))
    };
    let [method, target, version] = line.split(' ').collect::<Vec<_>>()[..] else {
        return Err(not_a_request_line());
    };
    let Some(&[major, b'.', minor]) = version.strip_prefix("HTTP/").map(str::as_bytes) else {
        return Err(not_a_request_line());
    };
    if method.is_empty() || target.is_empty() || !major.is_ascii_digit() || !minor.is_ascii_digit()
    {
        return Err(not_a_request_line());
    }
    let to_head = method == "HEAD";
    let unserved = |status| {
        let message = format!("the request's version is {version}: send HTTP/1.1");
        Refusal {
            status,
            message,
            to_head,
        }
    };
    match (major, minor) {
        // A later minor version is compatible with 1.1, the latest this server implements, so it is
        // served as 1.1.
        (b'1', b'1'..=b'9') => {}
        // A client of HTTP/1.0 doesn't read a chunked response, as most responses here are, so it
        // is told the version to send instead.
        (b'1', _) => return Err(unserved(426)),
        _ => return Err(unserved(505)),
    }
    let mut headers = Vec::new();
    for line in lines.take_while(|line| !line.is_empty()) {
        let Some((name, value)) = line
            .split_once(':')
            .filter(|(name, _)| !name.is_empty() && !name.contains(char::is_whitespace))
        else {
            let message = format!(
                "`{}` is not a header: send `<name>: <value>`",
                line.escape_debug()
            );
            return Err(Refusal {
                status: 400,
                message,
                to_head,
            });
        };
        headers.push((
            name.to_ascii_lowercase(),
            value.trim_matches([' ', '\t']).to_owned(),
        ));
    }
    Ok(Head {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
    })
}

fn body_length(headers: &[(String, String)], to_head: bool) -> Result<u64, Refusal> {
    if headers.iter().any(|(name, _)| name == "transfer-encoding") {
        let message = "a chunked body is refused: send its content-length instead";
        return Err(Refusal {
            status: 411,
            message: message.to_owned(),
            to_head,
        });
    }
    // Digits alone, as a length is written: parsing alone would take a sign too. Repeats of one
    // length are one.
    let mut lengths = headers
        .iter()
        .filter(|(name, _)| name == "content-length")
        .map(|(_, value)| {
            value
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| value.parse::<u64>().ok())
                .flatten()
        });
    let length = match lengths.next() {
        None => 0,
        Some(Some(length)) if lengths.all(|other| other == Some(length)) => length,
        Some(_) => {
            let message = "the content-length is not one number: send one";
            return Err(Refusal {
                status: 400,
                message: message.to_owned(),
                to_head,
            });
        }
    };
    if length > MAX_MODEL_REQUEST_BYTES {
        let message = format!("the body is {length} bytes: send at most {MAX_MODEL_REQUEST_BYTES}");
        return Err(Refusal {
            status: 413,
            message,
            to_head,
        });
    }
    Ok(length)
}

impl Request {
    pub(crate) fn busy(&self) -> Refusal {
        Refusal {
            status: 503,
            message: format!(
                "{MAX_MODEL_REQUESTS_IN_FLIGHT} model requests are in flight already: wait \
                 for one to finish"
            ),
            to_head: self.head.method == "HEAD",
        }
    }

    pub(crate) fn open(self, number: u32) -> Opening {
        let Head {
            method,
            target,
            headers,
        } = self.head;
        Opening {
            response: Response::Waiting {
                to_head: method == "HEAD",
            },
            message: FromSandbox::ModelRequest {
                request: number,
                method,
                path: target,
                headers,
                size: self.body.len() as u64,
            },
            body: self.body,
        }
    }
}

pub(crate) struct Opening {
    pub(crate) response: Response,
    pub(crate) message: FromSandbox,
    pub(crate) body: Vec<u8>,
}

pub(crate) enum Part {
    Head {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Data(Vec<u8>),
    End {
        cut: bool,
    },
}

pub(crate) enum Response {
    Waiting { to_head: bool },
    Bodiless,
    Chunked,
    Ended,
}

pub(crate) enum Render {
    Bytes(Vec<u8>),
    Nothing,
    Abort,
}

impl Response {
    pub(crate) fn render(&mut self, part: Part) -> Render {
        match (part, &*self) {
            (
                Part::Head {
                    status: 100..=199, ..
                },
                _,
            ) => Render::Abort,
            (
                Part::Head {
                    status,
                    mut headers,
                },
                Self::Waiting { to_head },
            ) => {
                headers.retain(|(name, _)| {
                    !FRAMING
                        .iter()
                        .any(|framing| name.eq_ignore_ascii_case(framing))
                });
                if *to_head || matches!(status, 204 | 304) {
                    *self = Self::Bodiless;
                } else {
                    headers.push(("transfer-encoding".to_owned(), "chunked".to_owned()));
                    *self = Self::Chunked;
                }
                Render::Bytes(write_head(status, &headers))
            }
            (Part::Data(_), Self::Bodiless) => Render::Nothing,
            (Part::Data(bytes), Self::Chunked) => {
                if bytes.is_empty() {
                    return Render::Nothing;
                }
                let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
                chunk.extend_from_slice(&bytes);
                chunk.extend_from_slice(b"\r\n");
                Render::Bytes(chunk)
            }
            (Part::End { cut: false }, Self::Bodiless)
            | (Part::End { cut: true }, Self::Chunked) => {
                *self = Self::Ended;
                Render::Nothing
            }
            (Part::End { cut: false }, Self::Chunked) => {
                *self = Self::Ended;
                Render::Bytes(b"0\r\n\r\n".to_vec())
            }
            _ => Render::Abort,
        }
    }
}

impl Refusal {
    pub(crate) fn bytes(self) -> Vec<u8> {
        let body = serde_json::json!({ "error": { "message": self.message } }).to_string();
        let length = body.len().to_string();
        let mut headers = vec![("content-type", "application/json")];
        if self.status == 426 {
            headers.extend([("upgrade", "HTTP/1.1"), ("connection", "upgrade")]);
        }
        headers.push(("content-length", &length));
        let mut bytes = write_head(self.status, &headers);
        if !self.to_head {
            bytes.extend_from_slice(body.as_bytes());
        }
        bytes
    }
}

/// Writes a response's status line and `headers`, then `connection: close`.
fn write_head(status: u16, headers: &[(impl Display, impl Display)]) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("connection: close\r\n\r\n");
    head.into_bytes()
}

// A status's reason phrase, which clients ignore; empty for the rarer ones.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        426 => "Upgrade Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}
