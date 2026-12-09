//! Loopback mock-server tests for EC2 instance launch, rollback, batched/chunked deletion,
//! console output decoding, and envelope reading.

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use aws::iam::Filling;
use aws::{Client, Credentials, Region};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ec2::{Ec2, Reached, Settings, envelope};
use engine::{Registry, RegistryConfig};
use provider::{
    Create, Creator as _, ImageRef, Provider as _, Role, RunTag, SandboxId, SandboxdRef,
    Sweep as _, UnixTime,
};
use schema::ir::{Name, Resources, User};
use schema::sandbox::PrivateDial;
use schema::workflow::MemoryBytes;
use serde_json::json;

#[derive(Clone, Debug)]
struct Req {
    method: String,
    target: String,
    body: String,
}

type Handler = Box<dyn FnMut(&Req) -> (&'static str, Vec<(String, String)>, String) + Send>;

struct MockAws {
    endpoint: String,
    requests: Arc<Mutex<Vec<Req>>>,
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    thread: Option<thread::JoinHandle<()>>,
}

impl MockAws {
    fn start(mut handler: Handler) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_bg = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let req = read_req(&mut stream);
                requests_bg.lock().unwrap().push(req.clone());
                let (status, headers, body) = handler(&req);
                write_resp(&mut stream, status, &headers, &body);
            }
        });
        Self {
            endpoint: format!("http://{addr}"),
            requests,
            stop,
            addr,
            thread: Some(thread),
        }
    }

    fn client(&self) -> Client {
        let region = Region::try_from("us-west-1".to_owned()).unwrap();
        let creds = Credentials {
            access_key_id: "AKIAEXAMPLE".to_owned(),
            secret_access_key: "SECRETEXAMPLE".to_owned(),
            session_token: None,
            expiration: None,
        };
        Client::for_testing(region, self.endpoint.clone(), creds).unwrap()
    }

    fn recorded(&self) -> Vec<Req> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockAws {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn read_req(stream: &mut TcpStream) -> Req {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    let _ = reader.read_line(&mut first);
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut len = 0_usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0_u8; len];
    if len > 0 {
        let _ = reader.read_exact(&mut body);
    }
    Req {
        method,
        target,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn write_resp(stream: &mut TcpStream, status: &str, headers: &[(String, String)], body: &str) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn test_settings() -> Settings {
    serde_json::from_value(json!({
        "region": "us-west-1",
        "images": { "registry": "aws", "roles": "pumpkin/roles", "sandboxd": "pumpkin/sandboxd" },
        "timer": {
            "group": "pumpkin",
            "role_arn": "arn:aws:iam::123456789012:role/pumpkin-timer",
        },
        "classes": {
            "cpu": {
                "template": "lt-0123456789abcdef0",
                "version": 1,
                "vcpus": 4,
                "memory_mib": 8192,
            }
        }
    }))
    .unwrap()
}

fn test_registry() -> Registry {
    let cfg: RegistryConfig =
        serde_json::from_value(json!({ "address": "127.0.0.1:5000" })).unwrap();
    Registry::loopback_http(cfg).unwrap()
}

fn test_dial() -> PrivateDial {
    PrivateDial {
        gateway: SocketAddr::from((Ipv4Addr::LOCALHOST, 7433)),
    }
}

fn test_create() -> Create {
    Create {
        run: RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap(),
        name: Name::from_static("agent-0"),
        role: Role {
            name: Name::from_static("agent"),
            user: User {
                uid: NonZeroU32::new(1000).unwrap(),
                gid: NonZeroU32::new(1000).unwrap(),
            },
            resources: Resources {
                cpu_millis: NonZeroU64::new(1000).unwrap(),
                memory_bytes: MemoryBytes::floor(NonZeroU64::new(1 << 30).unwrap()).unwrap(),
            },
            instances: NonZeroU32::new(1).unwrap(),
            companions: 0,
        },
        instance: 0,
        class: Name::from_static("cpu"),
        image: ImageRef::from("127.0.0.1:5000/pumpkin/roles@sha256:0000000000000000000000000000000000000000000000000000000000000000".to_owned()),
        assets: Vec::new(),
        sandboxd: SandboxdRef::from("127.0.0.1:5000/pumpkin/sandboxd@sha256:1111111111111111111111111111111111111111111111111111111111111111".to_owned()),
        ops: true,
        model: false,
        hard_end: UnixTime::after_epoch(Duration::from_secs(1_900_000_000)),
        by: UnixTime::after_epoch(Duration::from_secs(1_900_000_000)),
    }
}

fn form_param(body: &str, key: &str) -> Option<String> {
    body.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| v.to_owned())
    })
}

fn run_xml(id: &str) -> String {
    format!(
        r#"<RunInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><instancesSet><item><instanceId>{id}</instanceId></item></instancesSet></RunInstancesResponse>"#
    )
}

fn term_ok_xml() -> String {
    r#"<TerminateInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><instancesSet/></TerminateInstancesResponse>"#
        .to_owned()
}

fn sched_ok_json() -> String {
    r#"{"ScheduleArn":"arn:aws:scheduler:us-west-1:123456789012:schedule/pumpkin/s"}"#.to_owned()
}

fn describe_xml(entries: &[(&str, &str, &str)]) -> String {
    let mut items = String::new();
    for (id, state, run) in entries {
        let _ = write!(
            items,
            "<item><instanceId>{id}</instanceId>\
             <instanceState><name>{state}</name></instanceState>\
             <tagSet><item><key>pumpkin:run</key><value>{run}</value></item></tagSet></item>"
        );
    }
    format!(
        r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><reservationSet><item><instancesSet>{items}</instancesSet></item></reservationSet></DescribeInstancesResponse>"#
    )
}

fn ec2_err(code: &str) -> String {
    format!(
        r#"<Response><Errors><Error><Code>{code}</Code><Message>stub</Message></Error></Errors></Response>"#
    )
}

fn is_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn create_err(provider: &Ec2<'_>, create: &Create) -> String {
    provider
        .create(create, test_dial())
        .map(|_| ())
        .unwrap_err()
}

#[test]
fn create_instance_happy_path_and_fresh_tokens() {
    let mut describes = 0_usize;
    let mut launches = 0_usize;
    let mock = MockAws::start(Box::new(move |req| {
        if req.target.starts_with("/schedules/") {
            return ("200 OK", vec![], sched_ok_json());
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("RunInstances") => {
                launches += 1;
                (
                    "200 OK",
                    vec![],
                    run_xml(&format!("i-0123456789abcde0{launches}")),
                )
            }
            Some("DescribeInstances") => {
                describes += 1;
                let body = if describes == 1 {
                    describe_xml(&[])
                } else {
                    describe_xml(&[("i-0123456789abcde01", "running", "20261209-120000-0a000001")])
                };
                ("200 OK", vec![], body)
            }
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));

    let provider = Ec2::for_testing(
        &test_settings(),
        test_registry(),
        mock.client(),
        "123456789012",
        Duration::ZERO,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .unwrap();
    let create = test_create();
    let (created1, _) = provider.create(&create, test_dial()).unwrap();
    let (created2, _) = provider.create(&create, test_dial()).unwrap();
    assert_eq!(created1.id.as_str(), "i-0123456789abcde01");
    assert_eq!(created2.id.as_str(), "i-0123456789abcde02");

    let reqs = mock.recorded();
    let run_tokens: Vec<String> = reqs
        .iter()
        .filter(|r| form_param(&r.body, "Action").as_deref() == Some("RunInstances"))
        .map(|r| form_param(&r.body, "ClientToken").unwrap())
        .collect();
    assert!(run_tokens.len() == 2 && is_hex_64(&run_tokens[0]) && is_hex_64(&run_tokens[1]));
    assert_ne!(run_tokens[0], run_tokens[1]);

    let sched_tokens: Vec<String> = reqs
        .iter()
        .filter(|r| r.target.starts_with("/schedules/"))
        .map(|r| {
            serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["ClientToken"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert!(sched_tokens.len() == 2 && is_hex_64(&sched_tokens[0]) && is_hex_64(&sched_tokens[1]));
    assert_ne!(sched_tokens[0], sched_tokens[1]);
}

#[test]
fn create_instance_retries_with_stable_client_token() {
    let mut run_calls = 0_usize;
    let mut sched_calls = 0_usize;
    let mock = MockAws::start(Box::new(move |req| {
        if req.target.starts_with("/schedules/") {
            sched_calls += 1;
            if sched_calls == 1 {
                return (
                    "429 Too Many Requests",
                    vec![(
                        "x-amzn-errortype".to_owned(),
                        "ThrottlingException".to_owned(),
                    )],
                    "{}".to_owned(),
                );
            }
            return ("200 OK", vec![], sched_ok_json());
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("RunInstances") => {
                run_calls += 1;
                if run_calls == 1 {
                    return ("400 Bad Request", vec![], ec2_err("RequestLimitExceeded"));
                }
                ("200 OK", vec![], run_xml("i-0123456789abcdef0"))
            }
            Some("DescribeInstances") => (
                "200 OK",
                vec![],
                describe_xml(&[("i-0123456789abcdef0", "running", "20261209-120000-0a000001")]),
            ),
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));

    let provider = Ec2::for_testing(
        &test_settings(),
        test_registry(),
        mock.client(),
        "123456789012",
        Duration::ZERO,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .unwrap();
    let _ = provider.create(&test_create(), test_dial()).unwrap();

    let reqs = mock.recorded();
    let run_tokens: Vec<String> = reqs
        .iter()
        .filter(|r| form_param(&r.body, "Action").as_deref() == Some("RunInstances"))
        .map(|r| form_param(&r.body, "ClientToken").unwrap())
        .collect();
    assert_eq!(run_tokens.len(), 2);
    assert_eq!(run_tokens[0], run_tokens[1]);

    let sched_tokens: Vec<String> = reqs
        .iter()
        .filter(|r| r.target.starts_with("/schedules/"))
        .map(|r| {
            serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["ClientToken"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(sched_tokens.len(), 2);
    assert_eq!(sched_tokens[0], sched_tokens[1]);
}

#[test]
fn create_instance_rolls_back_on_set_timer_failure() {
    let mock = MockAws::start(Box::new(|req| {
        if req.target.starts_with("/schedules/") {
            return (
                "403 Forbidden",
                vec![(
                    "x-amzn-errortype".to_owned(),
                    "AccessDeniedException".to_owned(),
                )],
                r#"{"message":"denied"}"#.to_owned(),
            );
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("RunInstances") => ("200 OK", vec![], run_xml("i-0123456789abcdef0")),
            Some("TerminateInstances") => (
                "400 Bad Request",
                vec![],
                ec2_err("InvalidInstanceID.NotFound"),
            ),
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));
    let provider = Ec2::for_testing(
        &test_settings(),
        test_registry(),
        mock.client(),
        "123456789012",
        Duration::ZERO,
        Duration::ZERO,
        Duration::ZERO,
    )
    .unwrap();
    let err = create_err(&provider, &test_create());
    assert!(
        err.contains("rolling back instance i-0123456789abcdef0 also failed"),
        "got: {err}"
    );
    assert!(mock.recorded().iter().any(|r| {
        form_param(&r.body, "Action").as_deref() == Some("TerminateInstances")
            && form_param(&r.body, "InstanceId.1").as_deref() == Some("i-0123456789abcdef0")
    }));
}

#[test]
fn create_instance_rolls_back_instance_only_on_listed_failure() {
    let mock = MockAws::start(Box::new(|req| {
        if req.method == "POST" && req.target.starts_with("/schedules/") {
            return ("200 OK", vec![], sched_ok_json());
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("RunInstances") => ("200 OK", vec![], run_xml("i-0123456789abcdef0")),
            Some("DescribeInstances") => ("200 OK", vec![], describe_xml(&[])),
            Some("TerminateInstances") => ("200 OK", vec![], term_ok_xml()),
            other => panic!("unexpected req: {} {} ({other:?})", req.method, req.target),
        }
    }));
    let provider = Ec2::for_testing(
        &test_settings(),
        test_registry(),
        mock.client(),
        "123456789012",
        Duration::ZERO,
        Duration::ZERO,
        Duration::ZERO,
    )
    .unwrap();
    let err = create_err(&provider, &test_create());
    assert!(err.contains("didn't find instance"), "got: {err}");
    let reqs = mock.recorded();
    assert!(
        reqs.iter()
            .any(|r| { form_param(&r.body, "Action").as_deref() == Some("TerminateInstances") })
    );
    // Safety-net timer must stay armed during create rollback.
    assert!(!reqs.iter().any(|r| r.method == "DELETE"));
}

#[test]
fn delete_batches_chunks_at_200_and_isolates_failed_describe_chunks() {
    let run = RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap();
    let ids: Vec<SandboxId> = (0..205)
        .map(|i| SandboxId::from(format!("i-{i:017x}")))
        .collect();
    let mut describe_call = 0_usize;
    let mock = MockAws::start(Box::new(move |req| {
        if req.method == "DELETE" {
            return ("200 OK", vec![], String::new());
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("DescribeInstances") => {
                describe_call += 1;
                if describe_call == 2 {
                    return ("403 Forbidden", vec![], ec2_err("UnauthorizedOperation"));
                }
                let state = if describe_call == 1 {
                    "running"
                } else {
                    "terminated"
                };
                let entries: Vec<(String, &str, &str)> = (0..200)
                    .map(|i| (format!("i-{i:017x}"), state, "20261209-120000-0a000001"))
                    .collect();
                let refs: Vec<(&str, &str, &str)> = entries
                    .iter()
                    .map(|(id, s, r)| (id.as_str(), *s, *r))
                    .collect();
                ("200 OK", vec![], describe_xml(&refs))
            }
            Some("TerminateInstances") => ("200 OK", vec![], term_ok_xml()),
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));

    let reached = Reached::for_testing(
        mock.client(),
        "pumpkin",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .unwrap();
    let undeleted = reached.delete(&run, &ids).unwrap_err();
    for id in &ids[..200] {
        assert!(undeleted.why(id).is_none());
    }
    for id in &ids[200..] {
        assert!(undeleted.why(id).is_some());
    }
    let reqs = mock.recorded();
    let term_reqs: Vec<&Req> = reqs
        .iter()
        .filter(|r| form_param(&r.body, "Action").as_deref() == Some("TerminateInstances"))
        .collect();
    assert_eq!(term_reqs.len(), 1);
    assert!(form_param(&term_reqs[0].body, "InstanceId.200").is_some());
    assert_eq!(reqs.iter().filter(|r| r.method == "DELETE").count(), 200);
}

fn narrow_fallback_handler(
    req: &Req,
    describe_n: &mut usize,
) -> (&'static str, Vec<(String, String)>, String) {
    if req.method == "DELETE" {
        if req.target.contains("00000000000000002") {
            let hdr = (
                "x-amzn-errortype".to_owned(),
                "ResourceNotFoundException".to_owned(),
            );
            return ("404 Not Found", vec![hdr], String::new());
        }
        return ("200 OK", vec![], String::new());
    }
    match form_param(&req.body, "Action").as_deref() {
        Some("DescribeInstances") => {
            *describe_n += 1;
            let entries: &[(&str, &str, &str)] = if *describe_n == 1 {
                &[
                    ("i-00000000000000001", "running", "20261209-120000-0a000001"),
                    ("i-00000000000000002", "running", "20261209-120000-0a000001"),
                    ("i-00000000000000003", "running", "20261209-120000-0a000001"),
                    ("i-00000000000000004", "running", "20261209-120000-0a000099"),
                ]
            } else {
                &[
                    (
                        "i-00000000000000001",
                        "terminated",
                        "20261209-120000-0a000001",
                    ),
                    (
                        "i-00000000000000002",
                        "terminated",
                        "20261209-120000-0a000001",
                    ),
                ]
            };
            ("200 OK", vec![], describe_xml(entries))
        }
        Some("TerminateInstances") => {
            let blocked = form_param(&req.body, "InstanceId.2").is_some()
                || form_param(&req.body, "InstanceId.1").as_deref() == Some("i-00000000000000003");
            if blocked {
                ("403 Forbidden", vec![], ec2_err("UnauthorizedOperation"))
            } else {
                ("200 OK", vec![], term_ok_xml())
            }
        }
        other => (
            "400 Bad Request",
            vec![],
            ec2_err(&format!("Unexpected:{other:?}")),
        ),
    }
}

#[test]
fn delete_narrow_4xx_fallback_and_wrong_run_refusal() {
    let run = RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap();
    let ids = [
        SandboxId::from("i-00000000000000001".to_owned()),
        SandboxId::from("i-00000000000000002".to_owned()),
        SandboxId::from("i-00000000000000003".to_owned()),
        SandboxId::from("i-00000000000000004".to_owned()),
    ];
    let mut describe_n = 0_usize;
    let mock = MockAws::start(Box::new(move |req| {
        narrow_fallback_handler(req, &mut describe_n)
    }));
    let reached = Reached::for_testing(
        mock.client(),
        "pumpkin",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .unwrap();
    let undeleted = reached.delete(&run, &ids).unwrap_err();
    assert!(undeleted.why(&ids[0]).is_none() && undeleted.why(&ids[1]).is_none());
    assert!(undeleted.why(&ids[2]).is_some());
    assert!(
        undeleted
            .why(&ids[3])
            .unwrap()
            .contains("no sandbox of run")
    );
    let deletes = mock
        .recorded()
        .iter()
        .filter(|r| r.method == "DELETE")
        .count();
    assert_eq!(deletes, 2);
}

#[test]
fn delete_no_fallback_on_request_wide_auth() {
    let run = RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap();
    let ids = [
        SandboxId::from("i-00000000000000001".to_owned()),
        SandboxId::from("i-00000000000000002".to_owned()),
    ];
    let mock = MockAws::start(Box::new(|req| {
        match form_param(&req.body, "Action").as_deref() {
            Some("DescribeInstances") => (
                "200 OK",
                vec![],
                describe_xml(&[
                    ("i-00000000000000001", "running", "20261209-120000-0a000001"),
                    ("i-00000000000000002", "running", "20261209-120000-0a000001"),
                ]),
            ),
            Some("TerminateInstances") => {
                ("403 Forbidden", vec![], ec2_err("InvalidClientTokenId"))
            }
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));
    let reached = Reached::for_testing(
        mock.client(),
        "pumpkin",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .unwrap();
    let undeleted = reached.delete(&run, &ids).unwrap_err();
    assert!(undeleted.why(&ids[0]).is_some() && undeleted.why(&ids[1]).is_some());
    let terms = mock
        .recorded()
        .iter()
        .filter(|r| form_param(&r.body, "Action").as_deref() == Some("TerminateInstances"))
        .count();
    assert_eq!(terms, 1);
}

#[test]
fn delete_single_id_not_found_cleans_timer() {
    let run = RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap();
    let id = [SandboxId::from("i-00000000000000001".to_owned())];
    // Single-ID chunk returning InvalidInstanceID.NotFound is treated as ended and removes timer.
    let mock = MockAws::start(Box::new(|req| {
        if req.method == "DELETE" {
            return ("200 OK", vec![], String::new());
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("DescribeInstances") => (
                "200 OK",
                vec![],
                describe_xml(&[("i-00000000000000001", "running", "20261209-120000-0a000001")]),
            ),
            Some("TerminateInstances") => (
                "400 Bad Request",
                vec![],
                ec2_err("InvalidInstanceID.NotFound"),
            ),
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));
    let reached = Reached::for_testing(
        mock.client(),
        "pumpkin",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .unwrap();
    reached.delete(&run, &id).unwrap();
    let deletes = mock
        .recorded()
        .iter()
        .filter(|r| r.method == "DELETE")
        .count();
    assert_eq!(deletes, 1);
}

#[test]
fn read_console_contract() {
    let boot = STANDARD.encode("noise\npumpkin-ec2: ready\nmore noise\n");
    let mock = MockAws::start(Box::new(move |req| {
        match form_param(&req.body, "Action").as_deref() {
            Some("DescribeInstances") => {
                let entry = if form_param(&req.body, "Filter.1.Value.1").as_deref()
                    == Some("i-00000000000000001")
                {
                    ("i-00000000000000001", "running", "20261209-120000-0a000001")
                } else {
                    ("i-00000000000000002", "running", "20261209-120000-0a000099")
                };
                ("200 OK", vec![], describe_xml(&[entry]))
            }
            Some("GetConsoleOutput") => (
                "200 OK",
                vec![],
                format!(
                    r#"<GetConsoleOutputResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><output>{boot}</output></GetConsoleOutputResponse>"#
                ),
            ),
            other => (
                "400 Bad Request",
                vec![],
                ec2_err(&format!("Unexpected:{other:?}")),
            ),
        }
    }));
    let settings = test_settings();
    let provider = Ec2::for_testing(
        &settings,
        test_registry(),
        mock.client(),
        "123456789012",
        Duration::ZERO,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .unwrap();
    let run = RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap();
    let console = provider
        .console(&run, &SandboxId::from("i-00000000000000001".to_owned()))
        .unwrap();
    assert_eq!(console.text, "pumpkin-ec2: ready\n");
    assert!(
        provider
            .console(&run, &SandboxId::from("i-00000000000000002".to_owned()))
            .is_err()
    );
}

#[test]
fn envelope_fill_contract() {
    let mut lt_calls = 0_usize;
    let mock = MockAws::start(Box::new(move |req| {
        match form_param(&req.body, "Action").as_deref() {
            Some("DescribeLaunchTemplateVersions") => {
                lt_calls += 1;
                let body = if lt_calls == 1 {
                    r#"<DescribeLaunchTemplateVersionsResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><launchTemplateVersionSet><item><launchTemplateData><instanceType>c6a.4xlarge</instanceType><iamInstanceProfile><name>pumpkin-sandbox</name></iamInstanceProfile></launchTemplateData></item></launchTemplateVersionSet></DescribeLaunchTemplateVersionsResponse>"#
                } else {
                    r#"<DescribeLaunchTemplateVersionsResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><launchTemplateVersionSet/></DescribeLaunchTemplateVersionsResponse>"#
                };
                ("200 OK", vec![], body.to_owned())
            }
            Some("GetInstanceProfile") => (
                "200 OK",
                vec![],
                r#"<GetInstanceProfileResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><GetInstanceProfileResult><InstanceProfile><Arn>arn:aws:iam::123456789012:instance-profile/pumpkin-sandbox</Arn><Roles><member><Arn>arn:aws:iam::123456789012:role/pumpkin-sandbox</Arn></member></Roles></InstanceProfile></GetInstanceProfileResult></GetInstanceProfileResponse>"#
                    .to_owned(),
            ),
            other => ("400 Bad Request", vec![], ec2_err(&format!("Unexpected:{other:?}"))),
        }
    }));
    let settings = test_settings();
    let reg_cfg: RegistryConfig = serde_json::from_value(json!({
        "address": "123456789012.dkr.ecr.us-west-1.amazonaws.com"
    }))
    .unwrap();
    let mut filling = Filling::new("aws", "us-west-1", "123456789012");
    assert_eq!(
        envelope::fill_with_client(mock.client(), &settings, &reg_cfg, &mut filling).len(),
        0
    );
    assert_eq!(
        filling.get(&ec2::iam::SANDBOX_ROLE),
        Some("arn:aws:iam::123456789012:role/pumpkin-sandbox")
    );
    let mut filling2 = Filling::new("aws", "us-west-1", "123456789012");
    assert_eq!(
        envelope::fill_with_client(mock.client(), &settings, &reg_cfg, &mut filling2).len(),
        1
    );
}

#[test]
fn terminated_poll_keeps_unqueried_chunk_ids_on_chunk_failure() {
    let run = RunTag::try_from("20261209-120000-0a000001".to_owned()).unwrap();
    let ids: Vec<SandboxId> = (0..205)
        .map(|i| SandboxId::from(format!("i-{i:017x}")))
        .collect();
    let mut describe_call = 0_usize;
    let mock = MockAws::start(Box::new(move |req| {
        if req.method == "DELETE" {
            return ("200 OK", vec![], String::new());
        }
        match form_param(&req.body, "Action").as_deref() {
            Some("DescribeInstances") => {
                describe_call += 1;
                let mut requested = Vec::new();
                for n in 1..=205 {
                    let Some(id) = form_param(&req.body, &format!("Filter.1.Value.{n}")) else {
                        break;
                    };
                    requested.push(id);
                }
                match describe_call {
                    1 | 2 => {
                        let entries: Vec<(&str, &str, &str)> = requested
                            .iter()
                            .map(|id| (id.as_str(), "running", "20261209-120000-0a000001"))
                            .collect();
                        ("200 OK", vec![], describe_xml(&entries))
                    }
                    3 => {
                        let entries: Vec<(&str, &str, &str)> = requested
                            .iter()
                            .map(|id| (id.as_str(), "terminated", "20261209-120000-0a000001"))
                            .collect();
                        ("200 OK", vec![], describe_xml(&entries))
                    }
                    _ => ("403 Forbidden", vec![], ec2_err("UnauthorizedOperation")),
                }
            }
            Some("TerminateInstances") => ("200 OK", vec![], term_ok_xml()),
            other => panic!("unexpected req: {} {} ({other:?})", req.method, req.target),
        }
    }));

    let reached = Reached::for_testing(
        mock.client(),
        "timers",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .unwrap();
    let err = reached.delete(&run, &ids).unwrap_err();
    for id in &ids[..200] {
        assert!(
            err.why(id).is_none(),
            "chunk 1 id {} must be removed",
            id.as_str()
        );
    }
    for id in &ids[200..] {
        assert!(
            err.why(id).is_some(),
            "chunk 2 id {} must remain",
            id.as_str()
        );
    }
    assert_eq!(
        mock.recorded()
            .iter()
            .filter(|r| r.method == "DELETE")
            .count(),
        200
    );
}
