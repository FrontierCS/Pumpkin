//! Integration tests for the native `SigV4` AWS client, XML parser, endpoint resolver, `IMDSv2`,
//! credential cache, and all 12 AWS API operations.

#![expect(
    clippy::unwrap_used,
    reason = "test assertions and helpers fail the calling test directly"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use aws::{Credentials, EcrHost, Region};

mod credentials;
mod endpoints;
mod imds;
mod operations;
mod sigv4;
mod xml;

pub(crate) fn test_region() -> Region {
    Region::try_from("us-west-1".to_owned()).unwrap()
}

pub(crate) fn test_creds() -> Credentials {
    Credentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
        session_token: Some("session-token-123".to_owned()),
        expiration: None,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RecordedRequest {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct MockReply {
    pub(crate) status: &'static str,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    pub(crate) truncate_at: Option<usize>,
}

impl MockReply {
    pub(crate) fn ok_xml(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: "200 OK",
            headers: vec![("Content-Type".to_owned(), "text/xml".to_owned())],
            body: body.into(),
            truncate_at: None,
        }
    }

    pub(crate) fn ok_json(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: "200 OK",
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into(),
            truncate_at: None,
        }
    }

    pub(crate) fn status(status: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            truncate_at: None,
        }
    }

    pub(crate) fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub(crate) fn truncated(mut self, bytes_sent: usize) -> Self {
        self.truncate_at = Some(bytes_sent);
        self
    }
}

pub(crate) fn start_mock_server(
    replies: Vec<MockReply>,
) -> (
    String,
    Arc<Mutex<Vec<RecordedRequest>>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let handle = thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            recorded_bg.lock().unwrap().push(req);
            write_http_reply(&mut stream, &reply);
        }
    });
    (format!("http://{addr}"), recorded, handle)
}

pub(crate) fn read_http_request(stream: &mut TcpStream) -> RecordedRequest {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut headers = BTreeMap::new();
    let mut content_length = 0_usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    RecordedRequest {
        method,
        target,
        headers,
        body,
    }
}

pub(crate) fn write_http_reply(stream: &mut TcpStream, reply: &MockReply) {
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    );
    for (name, value) in &reply.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let body_to_send = match reply.truncate_at {
        Some(limit) => &reply.body[..limit.min(reply.body.len())],
        None => &reply.body,
    };
    let _ = stream.write_all(body_to_send);
    let _ = stream.flush();
}

#[test]
fn parses_ecr_hosts_across_partitions_fips_and_dualstack() {
    let cases = [
        (
            "123456789012.dkr.ecr.us-west-1.amazonaws.com",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.DKR.ECR.US-WEST-1.AMAZONAWS.COM",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.us-gov-west-1.amazonaws.com",
            "arn:aws-us-gov:ecr:us-gov-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.cn-north-1.amazonaws.com.cn",
            "arn:aws-cn:ecr:cn-north-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.us-iso-east-1.c2s.ic.gov",
            "arn:aws-iso:ecr:us-iso-east-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.us-isob-east-1.sc2s.sgov.gov",
            "arn:aws-iso-b:ecr:us-isob-east-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr-fips.us-west-1.amazonaws.com",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr-fips.us-gov-west-1.amazonaws.com",
            "arn:aws-us-gov:ecr:us-gov-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr-ecr.us-west-1.on.aws",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.DKR-ECR.US-EAST-1.ON.AWS",
            "arn:aws:ecr:us-east-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr-ecr-fips.us-west-1.on.aws",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr-ecr.us-gov-west-1.on.aws",
            "arn:aws-us-gov:ecr:us-gov-west-1:123456789012:repository/pumpkin/roles",
        ),
    ];
    for (host, expected_arn) in cases {
        let actual = EcrHost::parse(host).map(|parsed| parsed.repository_arn("pumpkin/roles"));
        assert_eq!(actual.as_deref(), Some(expected_arn), "{host}");
    }

    for invalid in [
        "ghcr.io",
        "12345.dkr.ecr.us-west-1.amazonaws.com",
        "12345678901a.dkr.ecr.us-west-1.amazonaws.com",
        "123456789012.dkr.ecr.us-west-1.on.aws",
        "123456789012.dkr-ecr.us-west-1.amazonaws.com",
        "123456789012.dkr.ecr.us-west-1.example.com",
    ] {
        assert!(
            EcrHost::parse(invalid).is_none(),
            "expected `{invalid}` to be rejected"
        );
    }
}
