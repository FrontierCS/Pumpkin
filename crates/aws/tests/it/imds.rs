//! `IMDSv2` contract tests for IPv4 metadata and IAM role credential retrieval.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use aws::imds::Imds;
use aws::{CredentialError, Sleeper};
use stdx::Deadline;

fn serve_imds(replies: Vec<(&'static str, String)>) -> (Imds, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        replies
            .into_iter()
            .map(|(status, body)| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut head = String::new();
                while reader.read_line(&mut head).unwrap() > 0 && !head.ends_with("\r\n\r\n") {}
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                head.to_ascii_lowercase()
            })
            .collect()
    });
    (Imds::at(format!("http://{address}/latest")), handle)
}

fn ok_creds_json(access_key: &str, secret: &str, token: &str) -> String {
    format!(
        r#"{{"Code":"Success","AccessKeyId":"{access_key}","SecretAccessKey":"{secret}","Token":"{token}","Expiration":"2030-01-01T00:00:00Z"}}"#
    )
}

#[test]
fn imds_contract() {
    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "10.0.1.42\n".to_owned()),
    ]);
    assert_eq!(imds.local_ipv4().unwrap(), Ipv4Addr::new(10, 0, 1, 42));
    let reqs = server.join().unwrap();
    assert!(reqs[0].starts_with("put /latest/api/token "));
    assert!(reqs[0].contains("x-aws-ec2-metadata-token-ttl-seconds: 60\r\n"));
    assert!(reqs[1].starts_with("get /latest/meta-data/local-ipv4 "));
    assert!(reqs[1].contains("x-aws-ec2-metadata-token: tok\r\n"));

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "203.0.113.7".to_owned()),
    ]);
    assert_eq!(imds.public_ipv4().unwrap(), Ipv4Addr::new(203, 0, 113, 7));
    assert!(server.join().unwrap()[1].starts_with("get /latest/meta-data/public-ipv4 "));

    let (imds, server) = serve_imds(vec![("403 Forbidden", String::new())]);
    assert!(imds.local_ipv4().unwrap_err().contains("403"));
    assert_eq!(server.join().unwrap().len(), 1);

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("404 Not Found", String::new()),
    ]);
    assert!(imds.public_ipv4().unwrap_err().contains("404"));
    assert_eq!(server.join().unwrap().len(), 2);

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "not-an-ip".to_owned()),
    ]);
    let error = imds.local_ipv4().unwrap_err();
    assert!(error.contains("local-ipv4") && error.contains("not-an-ip"));
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs an EC2 host with IMDSv2"]
fn live_local_ipv4() {
    assert!(!Imds::ec2().local_ipv4().unwrap().is_unspecified());
}

#[test]
fn imds_credentials_happy_path_and_role_encoding() {
    let body = ok_creds_json("ASIAEXAMPLE", "SUPERSECRETKEY", "SENSITIVETOKEN");
    let (imds, server) = serve_imds(vec![
        ("200 OK", "imds-tok".to_owned()),
        ("200 OK", "role+name@host\n".to_owned()),
        ("200 OK", body),
    ]);
    let creds = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 1, &Sleeper::Noop)
        .unwrap();
    assert_eq!(creds.access_key_id, "ASIAEXAMPLE");
    assert_eq!(creds.secret_access_key, "SUPERSECRETKEY");
    assert_eq!(creds.session_token.as_deref(), Some("SENSITIVETOKEN"));
    let debug = format!("{creds:?}");
    assert!(!debug.contains("SUPERSECRETKEY") && !debug.contains("SENSITIVETOKEN"));
    let reqs = server.join().unwrap();
    assert!(
        reqs[2].starts_with("get /latest/meta-data/iam/security-credentials/role%2bname%40host ")
    );
}

#[test]
fn imds_credentials_non_retryable_profile_and_status_errors() {
    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("404 Not Found", String::new()),
    ]);
    let err = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 3, &Sleeper::Noop)
        .unwrap_err();
    assert!(err.to_string().contains("no IAM instance profile"));
    assert_eq!(server.join().unwrap().len(), 2);

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "  \n\t ".to_owned()),
    ]);
    let err = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 3, &Sleeper::Noop)
        .unwrap_err();
    assert!(err.to_string().contains("no IAM instance profile"));
    assert_eq!(server.join().unwrap().len(), 2);

    let (imds, server) = serve_imds(vec![("403 Forbidden", String::new())]);
    assert!(
        imds.credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 3, &Sleeper::Noop)
            .is_err()
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn imds_credentials_retries_401_and_5xx_across_all_three_steps() {
    let body = ok_creds_json("ASIARETRIED", "SECRET", "TOKEN");
    let (imds, server) = serve_imds(vec![
        ("500 Internal Server Error", String::new()),
        ("200 OK", "tok1".to_owned()),
        ("401 Unauthorized", String::new()),
        ("200 OK", "tok2".to_owned()),
        ("200 OK", "pumpkin-controller".to_owned()),
        ("200 OK", body),
    ]);
    let creds = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 3, &Sleeper::Noop)
        .unwrap();
    assert_eq!(creds.access_key_id, "ASIARETRIED");
    assert_eq!(server.join().unwrap().len(), 6);

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok1".to_owned()),
        ("200 OK", "pumpkin-controller".to_owned()),
        ("401 Unauthorized", String::new()),
        ("200 OK", "tok2".to_owned()),
        ("200 OK", "pumpkin-controller".to_owned()),
        ("200 OK", ok_creds_json("ASIA401C", "SECRET", "TOKEN")),
    ]);
    let creds = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 3, &Sleeper::Noop)
        .unwrap();
    assert_eq!(creds.access_key_id, "ASIA401C");
    assert_eq!(server.join().unwrap().len(), 6);
}

#[test]
fn imds_credentials_rejects_bad_role_bad_code_and_redacts_json_errors() {
    for bad_role in ["../etc/passwd", ".", "..", "bad role", &"a".repeat(65)] {
        let (imds, server) = serve_imds(vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", bad_role.to_owned()),
        ]);
        assert!(
            imds.credentials_with_sleeper(
                Deadline::after(Duration::from_secs(5)),
                3,
                &Sleeper::Noop,
            )
            .is_err(),
            "role `{bad_role}` should fail"
        );
        assert_eq!(server.join().unwrap().len(), 2);
    }

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "role".to_owned()),
        (
            "200 OK",
            r#"{"Code":"AssumeRoleUnauthorizedAccess","SecretAccessKey":"LEAKME"}"#.to_owned(),
        ),
    ]);
    let err = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 1, &Sleeper::Noop)
        .unwrap_err()
        .to_string();
    assert!(!err.contains("LEAKME") && !err.contains("AssumeRoleUnauthorizedAccess"));
    let _ = server.join();

    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "role".to_owned()),
        (
            "200 OK",
            r#"{"SecretAccessKey":"SUPERLEAK", broken"#.to_owned(),
        ),
    ]);
    let err = imds
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 1, &Sleeper::Noop)
        .unwrap_err()
        .to_string();
    assert!(err.contains("line") && err.contains("column") && !err.contains("SUPERLEAK"));
    let _ = server.join();
}

#[test]
fn imds_credentials_enforces_exact_body_limits_and_deadline() {
    let prefix = r#"{"Code":"Success","AccessKeyId":"ASIA1","SecretAccessKey":"SEC1","Token":""#;
    let suffix = r#"","Expiration":"2030-01-01T00:00:00Z"}"#;
    let pad = 16 * 1024 - prefix.len() - suffix.len();
    let exact = format!("{prefix}{}{suffix}", "t".repeat(pad));
    assert_eq!(exact.len(), 16 * 1024);
    let (imds, server) = serve_imds(vec![
        ("200 OK", "a".repeat(4 * 1024)),
        ("200 OK", "role".to_owned()),
        ("200 OK", exact),
    ]);
    assert!(
        imds.credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 1, &Sleeper::Noop)
            .is_ok()
    );
    let _ = server.join();

    let over = format!("{prefix}{}{suffix}", "t".repeat(pad + 1));
    let (imds, server) = serve_imds(vec![
        ("200 OK", "tok".to_owned()),
        ("200 OK", "role".to_owned()),
        ("200 OK", over),
    ]);
    assert!(
        imds.credentials_with_sleeper(Deadline::after(Duration::from_secs(5)), 1, &Sleeper::Noop)
            .is_err()
    );
    let _ = server.join();

    let (imds, _server) = serve_imds(vec![]);
    let err = imds
        .credentials_with_sleeper(Deadline::after(Duration::ZERO), 1, &Sleeper::Noop)
        .unwrap_err();
    assert!(matches!(err, CredentialError::DeadlineExceeded));
}

#[test]
fn imds_backoff_skips_sleep_past_deadline_and_sub_timeout_is_not_caller_deadline() {
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let (imds, server) = serve_imds(vec![("500 Internal Server Error", String::new())]);
    let err = imds
        .credentials_with_sleeper(
            Deadline::after(Duration::from_millis(20)),
            3,
            &Sleeper::Record(Arc::clone(&sleeps)),
        )
        .unwrap_err();
    assert!(matches!(err, CredentialError::DeadlineExceeded));
    assert!(sleeps.lock().unwrap().is_empty());
    assert_eq!(server.join().unwrap().len(), 1);

    // An IMDS stall under a long caller deadline fails with CredentialError::Failed, not
    // DeadlineExceeded.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel::<()>();
    let stall = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        let _ = rx.recv();
    });
    let stalled = Imds::at(format!("http://{addr}/latest"));
    let err = stalled
        .credentials_with_sleeper(Deadline::after(Duration::from_secs(60)), 1, &Sleeper::Noop)
        .unwrap_err();
    drop(tx);
    stall.join().unwrap();
    assert!(
        matches!(err, CredentialError::Failed(ref msg) if msg.contains("timed out")),
        "expected Failed(timed out), got: {err:?}"
    );
}
