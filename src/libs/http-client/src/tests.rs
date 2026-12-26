use std::io::ErrorKind;
use std::time::Duration;

use ureq_proto::parser::try_parse_request;

use crate::http::Request;
use crate::{Exchange, Step, live, redirect};

const URL: &str = "https://api.example:8443/v1/responses?stream=true";
const CHUNKED: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n";

#[test]
fn redirects_resolve_paths_without_rewriting_queries() {
    let base = URL.parse().unwrap();
    for (location, expected) in [
        ("https://cdn.test/b", "https://cdn.test/b"),
        ("//cdn.test/a/../b", "https://cdn.test/b"),
        ("/b#ignored", "https://api.example:8443/b"),
        ("../b?p=/../c", "https://api.example:8443/b?p=/../c"),
        ("./next/%2E%2E", "https://api.example:8443/v1/next/%2E%2E"),
        ("?p=a/b", "https://api.example:8443/v1/responses?p=a/b"),
        ("#here", URL),
    ] {
        assert_eq!(redirect(&base, location).unwrap(), expected);
    }
    for target in [
        "https://cdn.test:65536/file",
        "https://cdn.test:+443/",
        "https://[::1]x:443/",
    ] {
        assert!(redirect(&base, target).is_err());
    }
    assert_eq!(
        redirect(&base, "//[::1]/file").unwrap(),
        "https://[::1]/file"
    );
    assert!(redirect(&base, "//user@cdn.test/path").is_err());
}

fn encoded(request: Request<Vec<u8>>) -> Vec<u8> {
    let mut exchange = Exchange::new(request).unwrap();
    let mut wire = Vec::new();
    while let Step::Write(bytes) = exchange.step().unwrap() {
        assert!(!bytes.is_empty() && bytes.len() <= 16 * 1024);
        let n = bytes.len().min(37);
        wire.extend_from_slice(&bytes[..n]);
        exchange.written(n);
    }
    assert!(matches!(exchange.step().unwrap(), Step::Read(_)));
    wire
}

#[test]
fn short_writes_preserve_one_framed_request() {
    let body = vec![b'a'; 65_537];
    let request = Request::post(URL)
        .header("content-type", "application/json")
        .header("authorization", "Bearer test")
        .header("expect", "100-continue")
        .header("user-agent", "model-client")
        .body(body.clone())
        .unwrap();
    let wire = encoded(request);
    let (used, head) = try_parse_request::<128>(&wire).unwrap().unwrap();
    assert!(wire.starts_with(b"POST /v1/responses?stream=true HTTP/1.1\r\n"));
    assert_eq!(&wire[used..], body);
    for (name, value) in [
        ("content-length", "65537"),
        ("host", "api.example:8443"),
        ("authorization", "Bearer test"),
        ("accept-encoding", "identity"),
        ("accept", "*/*"),
        ("user-agent", "model-client"),
        ("connection", "close"),
        ("content-type", "application/json"),
    ] {
        assert_eq!(head.headers()[name], value);
    }
}

#[test]
fn get_has_no_body_framing() {
    let request = Request::get(URL)
        .header("content-length", "7")
        .header("transfer-encoding", "chunked")
        .body(Vec::new())
        .unwrap();
    let wire = encoded(request);
    let (used, head) = try_parse_request::<128>(&wire).unwrap().unwrap();
    assert!(wire.starts_with(b"GET /v1/responses?stream=true HTTP/1.1\r\n"));
    assert_eq!(used, wire.len());
    assert_eq!(head.headers()["host"], "api.example:8443");
    assert!(!head.headers().contains_key("content-length"));
    assert!(!head.headers().contains_key("transfer-encoding"));
    let request = Request::get(URL).body(vec![1]).unwrap();
    assert!(matches!(Exchange::new(request), Err(e) if e.kind() == ErrorKind::InvalidInput));
}

#[test]
fn an_empty_put_has_a_zero_content_length() {
    let request = Request::put(URL)
        .header("content-length", "7")
        .header("transfer-encoding", "chunked")
        .body(Vec::new())
        .unwrap();
    let wire = encoded(request);
    let (used, head) = try_parse_request::<128>(&wire).unwrap().unwrap();
    assert!(wire.starts_with(b"PUT /v1/responses?stream=true HTTP/1.1\r\n"));
    assert_eq!(used, wire.len());
    assert_eq!(head.headers()["content-length"], "0");
    assert!(!head.headers().contains_key("transfer-encoding"));
    let request = Request::put(URL).body(vec![1]).unwrap();
    assert!(matches!(Exchange::new(request), Err(e) if e.kind() == ErrorKind::InvalidInput));
}

#[test]
fn an_early_final_response_ends_an_upload() {
    let request = Request::post(URL).body(vec![0; 100_000]).unwrap();
    let mut exchange = Exchange::new(request).unwrap();
    let Step::Write(head) = exchange.step().unwrap() else {
        panic!()
    };
    let n = head.len();
    exchange.written(n);
    exchange.received(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 413 ");
    assert!(matches!(exchange.step().unwrap(), Step::Write(_)));
    exchange.received(b"Too Large\r\nContent-Length: 0\r\n\r\n");
    assert!(matches!(exchange.step().unwrap(), Step::Head(head) if head.status() == 413));
    assert!(matches!(exchange.step().unwrap(), Step::Complete));
}

fn sent() -> Exchange {
    let mut exchange = Exchange::new(Request::post(URL).body(Vec::new()).unwrap()).unwrap();
    while let Step::Write(bytes) = exchange.step().unwrap() {
        let n = bytes.len();
        exchange.written(n);
    }
    assert!(matches!(exchange.step().unwrap(), Step::Read(_)));
    exchange
}

#[test]
fn fragmented_heads_chunks_and_trailers() {
    let body = "a\r\n\r\n".repeat(20_000);
    let wire = format!(
        "HTTP/1.1 103 Early Hints\r\nLink: </early>\r\n\r\n\
        HTTP/1.1 100 Continue\r\nX-Info: ready\r\n\r\n\
        HTTP/1.1 200 OK\r\nx-request-id: req\r\nTransfer-Encoding: chunked\r\n\r\n\
        2;name=val\r\nhi\r\n{:x}\r\n{body}\r\n0\r\nX-Trailer: {}\r\n\r\n",
        body.len(),
        "x".repeat(32 * 1024)
    );
    for fragment in [1, 17, wire.len()] {
        let mut input = wire.as_bytes();
        let mut exchange = sent();
        let mut headed = false;
        let mut data = Vec::new();
        loop {
            match exchange.step().unwrap() {
                Step::Read(limit) => {
                    assert_eq!(exchange.read_limit(), limit);
                    assert_ne!(input, b"");
                    let n = limit.min(input.len()).min(fragment);
                    exchange.received(input.split_off(..n).unwrap());
                }
                Step::Head(head) => {
                    assert!(!headed);
                    assert_eq!(head.status(), 200);
                    assert_eq!(head.headers()["x-request-id"], "req");
                    headed = true;
                }
                Step::Data(bytes) => {
                    assert!(headed && !bytes.is_empty());
                    assert!(bytes.len() <= fragment);
                    data.extend_from_slice(bytes);
                }
                Step::Complete => break,
                Step::Write(_) => panic!(),
            }
        }
        assert_eq!(input, b"");
        assert_eq!(data, format!("hi{body}").as_bytes());
    }
}

#[test]
fn a_known_length_needs_no_eof() {
    let mut exchange = sent();
    exchange.received(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nab");
    assert!(matches!(exchange.step().unwrap(), Step::Head(_)));
    assert!(matches!(exchange.step().unwrap(), Step::Data(b"ab")));
    assert!(matches!(exchange.step().unwrap(), Step::Read(_)));
    exchange.received(b"cd");
    assert!(matches!(exchange.step().unwrap(), Step::Data(b"cd")));
    assert!(matches!(exchange.step().unwrap(), Step::Complete));
}

#[test]
fn only_close_delimited_bodies_finish_on_eof() {
    let mut exchange = sent();
    exchange.received(b"HTTP/1.1 200 OK\r\nContent-Length:");
    assert!(matches!(exchange.step().unwrap(), Step::Read(_)));
    exchange.received(&[]);
    assert!(matches!(exchange.step(), Err(e) if e.kind() == ErrorKind::UnexpectedEof));

    let mut exchange = sent();
    exchange.received(b"HTTP/1.0 301 Moved\r\nLocation: /elsewhere\r\n\r\nabc");
    assert!(matches!(exchange.step().unwrap(), Step::Head(h) if h.status() == 301));
    assert!(matches!(exchange.step().unwrap(), Step::Data(b"abc")));
    assert!(matches!(exchange.step().unwrap(), Step::Read(_)));
    exchange.received(&[]);
    assert!(matches!(exchange.step().unwrap(), Step::Complete));

    for wire in [
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabc".to_owned(),
        format!("{CHUNKED}4\r\nabc"),
        format!("{CHUNKED}3\r\nabc\r\n0\r\n"),
    ] {
        let mut exchange = sent();
        exchange.received(wire.as_bytes());
        assert!(matches!(exchange.step().unwrap(), Step::Head(_)));
        assert!(matches!(exchange.step().unwrap(), Step::Data(b"abc")));
        assert!(matches!(exchange.step().unwrap(), Step::Read(_)));
        exchange.received(&[]);
        assert!(matches!(exchange.step(), Err(e) if e.kind() == ErrorKind::UnexpectedEof));
    }
}

#[test]
fn a_bad_chunk_preserves_preceding_data() {
    let mut exchange = sent();
    exchange.received(format!("{CHUNKED}3\r\nabc\r\nG\r\n").as_bytes());
    assert!(matches!(exchange.step().unwrap(), Step::Head(_)));
    assert!(matches!(exchange.step().unwrap(), Step::Data(b"abc")));
    assert!(matches!(exchange.step(), Err(e) if e.kind() == ErrorKind::InvalidData));
}

#[test]
fn malformed_and_oversized_heads_fail_before_delivery() {
    for head in [
        "\r\n\r\nHTTP/1.1 204 No Content",
        "HTTP/1.1 200 OK\nContent-Length: 4\n\n",
        "HTTP/1.1 101 Switching Protocols",
        "HTTP/1.1 099 Invalid",
        "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 4",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 0",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked",
    ] {
        let mut exchange = sent();
        exchange.received(format!("{head}\r\n\r\n").as_bytes());
        assert!(matches!(exchange.step(), Err(e) if e.kind() == ErrorKind::InvalidData));
    }
    let mut exchange = sent();
    let oversized = format!("HTTP/1.1 200 OK\r\nX: {}", "a".repeat(64 * 1024));
    let mut bytes = oversized.as_bytes();
    loop {
        match exchange.step() {
            Ok(Step::Read(limit)) => {
                assert!(limit > 0 && bytes.len() >= limit);
                exchange.received(bytes.split_off(..limit).unwrap());
            }
            Err(e) if e.kind() == ErrorKind::InvalidData => break,
            _ => panic!("expected the next read or a rejection of the head"),
        }
    }
    assert_eq!(oversized.len() - bytes.len(), 64 * 1024);
}

#[test]
fn send_http_and_send_https_require_matching_url_schemes() {
    let timeout = Duration::from_secs(5);
    let secured = Request::get("https://127.0.0.1/path")
        .body(Vec::new())
        .unwrap();
    assert!(matches!(
        live::send_http(secured, timeout, timeout),
        Err(e) if e.kind() == ErrorKind::InvalidInput
    ));

    let plain = Request::get("http://127.0.0.1/path")
        .body(Vec::new())
        .unwrap();
    let tls = tls::Client::web_pki();
    assert!(matches!(
        live::send_https(plain, &tls, timeout, timeout),
        Err(e) if e.kind() == ErrorKind::InvalidInput
    ));
}
