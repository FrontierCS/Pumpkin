//! The rayrun provider's settings and its sweep, against a stand-in for rayrun's documented API.
#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::fs;
use std::io::{BufReader, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::thread::{self, JoinHandle};

use provider::{RunTag, SandboxId, Sweep};
use rayrun::{Rayrun, Settings};
use schema::ir::Name;
use test_support::http::read_request;

fn settings(url: &str, token: &Path) -> Settings {
    let text = format!(
        r#"
url = "{url}"
token_file = "{}"
image_prefix = "pumpkin"
classes.cpu2 = {{ cpu_cores = 2, memory_mb = 4096 }}
"#,
        token.display()
    );
    toml::from_str(&text).unwrap()
}

#[test]
fn classes_become_offers() {
    let dir = test_support::TestDir::new();
    let token = dir.path().join("token");
    fs::write(&token, "tok").unwrap();
    let settings = settings("https://api.rayrunos.com/v1", &token);
    let classes = settings.classes();
    let class = &classes[&Name::from_static("cpu2")];
    assert_eq!(class.offers.cpu_millis.get(), 2000);
    assert_eq!(class.offers.memory_bytes.get(), 4096 << 20);
    assert_eq!(class.startup_seconds.get(), 120);
    assert!(class.offers.gpu.is_none());
    assert!(!class.offers.companions);
    assert!(class.offers.assets);
}

#[test]
fn a_relative_token_moves_with_the_configuration() {
    let dir = test_support::TestDir::new();
    let token = dir.path().join("token");
    fs::write(&token, "tok").unwrap();
    let text = r#"
url = "https://api.rayrunos.com/v1"
token_file = "token"
image_prefix = "pumpkin"
classes.cpu2 = { cpu_cores = 2, memory_mb = 4096 }
"#;
    let mut settings = toml::from_str::<Settings>(text).unwrap();
    settings.resolve(dir.path());
    assert!(Rayrun::reach(&settings).is_ok());
}

#[test]
fn settings_refuse_what_rayrun_would() {
    let dir = test_support::TestDir::new();
    let token = dir.path().join("token");
    fs::write(&token, "tok").unwrap();
    let refusals = [
        settings_text("ftp://api.rayrunos.com/v1", &token, "pumpkin", 2, 4096),
        settings_text("http://api.rayrunos.com/v1", &token, "pumpkin", 2, 4096),
        settings_text(
            "https://user@api.rayrunos.com/v1",
            &token,
            "pumpkin",
            2,
            4096,
        ),
        settings_text(
            "https://api.rayrunos.com/v1?x=1",
            &token,
            "pumpkin",
            2,
            4096,
        ),
        settings_text("https://api.rayrunos.com/v1#x", &token, "pumpkin", 2, 4096),
        settings_text("https://[::1]/v1", &token, "pumpkin", 2, 4096),
        settings_text("https://api.rayrunos.com/v1", &token, "Pumpkin", 2, 4096),
        settings_text("https://api.rayrunos.com/v1", &token, "pumpkin", 33, 4096),
        settings_text("https://api.rayrunos.com/v1", &token, "pumpkin", 2, 256),
    ];
    for text in refusals {
        assert!(
            toml::from_str::<Settings>(&text).is_err(),
            "settings were accepted: {text}"
        );
    }
    let loopback = settings_text("http://127.0.0.1:8080/v1", &token, "pumpkin", 2, 4096);
    assert!(
        toml::from_str::<Settings>(&loopback).is_ok(),
        "loopback settings were refused: {loopback}"
    );
}

fn settings_text(url: &str, token: &Path, prefix: &str, cpu: u64, memory: u64) -> String {
    format!(
        r#"
url = "{url}"
token_file = "{}"
image_prefix = "{prefix}"
classes.cpu2 = {{ cpu_cores = {cpu}, memory_mb = {memory} }}
"#,
        token.display()
    )
}

#[test]
fn lists_a_runs_sandboxes_but_terminated_ones() {
    let dir = test_support::TestDir::new();
    let token = dir.path().join("token");
    fs::write(&token, "tok").unwrap();
    let run = RunTag::try_from("pk-test".to_owned()).unwrap();
    let body = format!(
        r#"{{"sandboxes":[
            {{"id":"a","status":"Running","labels":{{"pumpkin.run":"{}"}}}},
            {{"id":"b","status":"Terminated","labels":{{}}}}
        ]}}"#,
        run.as_str()
    );
    let path = format!("/v1/sandboxes?label=pumpkin.run={}", run.as_str());
    let (address, server) = serve(vec![Reply::new("GET", path, 200, body)]);
    let settings = settings(&format!("http://{address}/v1"), &token);
    let reached = Rayrun::reach(&settings).unwrap();
    let listed = Sweep::list(&reached, &run).unwrap();
    server.join().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.as_str(), "a");
    assert!(!listed[0].ended);
}

#[test]
fn deletes_its_own_sandboxes_and_leaves_another_runs() {
    let dir = test_support::TestDir::new();
    let token = dir.path().join("token");
    fs::write(&token, "tok").unwrap();
    let run = RunTag::try_from("pk-test".to_owned()).unwrap();
    let own = format!(
        r#"{{"id":"a","status":"Running","labels":{{"pumpkin.run":"{}"}}}}"#,
        run.as_str()
    );
    let other = r#"{"id":"b","status":"Running","labels":{"pumpkin.run":"pk-other"}}"#.to_owned();
    let (address, server) = serve(vec![
        Reply::new("GET", "/v1/sandboxes/a".to_owned(), 200, own),
        Reply::new("DELETE", "/v1/sandboxes/a".to_owned(), 204, String::new()),
        Reply::new("GET", "/v1/sandboxes/b".to_owned(), 200, other),
    ]);
    let settings = settings(&format!("http://{address}/v1"), &token);
    let reached = Rayrun::reach(&settings).unwrap();
    let ours = SandboxId::from("a".to_owned());
    let theirs = SandboxId::from("b".to_owned());
    let failed = Sweep::delete(&reached, &run, &[ours.clone(), theirs.clone()]).unwrap_err();
    server.join().unwrap();
    assert!(failed.why(&ours).is_none());
    assert!(failed.why(&theirs).is_some());
}

struct Reply {
    method: &'static str,
    path: String,
    status: u16,
    body: String,
}

impl Reply {
    fn new(method: &'static str, path: String, status: u16, body: String) -> Self {
        Self {
            method,
            path,
            status,
            body,
        }
    }
}

fn serve(replies: Vec<Reply>) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (line, _headers, _body) = read_request(&mut reader);
            assert_eq!(line, format!("{} {} HTTP/1.1", reply.method, reply.path));
            respond(&mut stream, reply.status, &reply.body);
        }
    });
    (address, server)
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        204 => "No Content",
        _ => "OK",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: \
         application/json\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    stream.flush().unwrap();
}
