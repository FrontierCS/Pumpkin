//! Credential resolution precedence, fail-closed checks, `export-credentials` stubbing,
//! proactive/reactive refresh windows, coalescing, and clock-skew calibration tests.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::str::FromStr as _;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use aws::iam::Call;
use aws::{
    Bound, Client, ClientConfig, ClockSource, Credentials, Env, ErrorKind, Operation, Sleeper,
};
use jiff::{SignedDuration, Timestamp};
use stdx::Deadline;
use test_support::TestDir;

use super::{MockReply, start_mock_server, test_region};

static STS_CALL: Call = Call::open(Operation::StsGetCallerIdentity);

static EC2_DESCRIBE_CALL: Call = Call::open(Operation::Ec2DescribeInstances);

const STS_OK: &str = r#"<GetCallerIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <GetCallerIdentityResult>
    <Arn>arn:aws:sts::123456789012:assumed-role/test/session</Arn>
    <Account>123456789012</Account>
  </GetCallerIdentityResult>
</GetCallerIdentityResponse>"#;

fn env_map(pairs: &[(&str, &str)]) -> Env {
    Env::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect(),
    )
}

fn write_script(dir: &TestDir, name: &str, body: &str) -> OsString {
    let path = dir.path().join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
    path.into_os_string()
}

fn imds_creds_reply(key: &str, exp: Timestamp) -> String {
    format!(
        r#"{{"Code":"Success","AccessKeyId":"{key}","SecretAccessKey":"SEC-{key}","Token":"TOK-{key}","Expiration":"{exp}"}}"#
    )
}

fn start_imds_sequence(
    items: Vec<(&'static str, String)>,
    gate: Option<(usize, Arc<Barrier>)>,
) -> (String, thread::JoinHandle<usize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut count = 0_usize;
        let mut role_hits = 0_usize;
        for (status, body) in items {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut head = String::new();
            while reader.read_line(&mut head).unwrap() > 0 && !head.ends_with("\r\n\r\n") {}
            count += 1;
            if head
                .to_ascii_lowercase()
                .contains("security-credentials/role")
            {
                role_hits += 1;
                if let Some((target_hit, barrier)) = &gate
                    && role_hits == *target_hit
                {
                    barrier.wait();
                    barrier.wait();
                }
            }
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
        count
    });
    (format!("http://{addr}/latest"), handle)
}

#[test]
fn env_normalization_non_utf8_and_partial_fail_closed() {
    let mut map = BTreeMap::new();
    map.insert("NON_UTF8".to_owned(), OsString::from_vec(vec![0xff, 0xfe]));
    map.insert("EMPTY".to_owned(), OsString::new());
    let env = Env::Map(map);
    assert!(env.get_non_empty_os("NON_UTF8").is_some());
    assert!(env.get_non_empty("NON_UTF8").is_none());
    assert!(env.get_non_empty_os("EMPTY").is_none());

    // Empty AWS_SESSION_TOKEN normalizes to None while valid key + secret succeed.
    let cfg = ClientConfig {
        env: env_map(&[
            ("AWS_ACCESS_KEY_ID", "AKIAVALID"),
            ("AWS_SECRET_ACCESS_KEY", "SECRETVALID"),
            ("AWS_SESSION_TOKEN", ""),
            ("AWS_PROFILE", ""),
            ("AWS_ENDPOINT_URL", ""),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ]),
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    assert!(Client::connect_with_config(test_region(), cfg, Bound::Call).is_ok());

    for partial in [
        &[("AWS_ACCESS_KEY_ID", "AKIAONLY")][..],
        &[("AWS_SECRET_ACCESS_KEY", "SECRETONLY")][..],
        &[("AWS_SESSION_TOKEN", "TOKENONLY")][..],
        &[("AWS_ACCESS_KEY_ID", "AKIA"), ("AWS_SESSION_TOKEN", "TOK")][..],
    ] {
        let cfg = ClientConfig {
            env: env_map(partial),
            sleeper: Sleeper::Noop,
            ..ClientConfig::default()
        };
        assert!(Client::connect_with_config(test_region(), cfg, Bound::Call).is_err());
    }

    for bad_secret in ["has space", "line\nbreak", "del\x7f", "utf8-é", ""] {
        let cfg = ClientConfig {
            env: Env::Map(BTreeMap::new()),
            static_credentials: Some(Credentials {
                access_key_id: "AKIA1".to_owned(),
                secret_access_key: bad_secret.to_owned(),
                session_token: None,
                expiration: None,
            }),
            sleeper: Sleeper::Noop,
            ..ClientConfig::default()
        };
        assert!(Client::connect_with_config(test_region(), cfg, Bound::Call).is_err());
    }
}

#[test]
fn explicit_credential_vars_and_credentials_file_fail_closed() {
    let dir = TestDir::new();
    let missing_prog = dir.path().join("no-such-aws").into_os_string();
    for var in [
        "AWS_PROFILE",
        "AWS_DEFAULT_PROFILE",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CONFIG_FILE",
    ] {
        let cfg = ClientConfig {
            env: env_map(&[(var, "/nonexistent/path-or-profile")]),
            export_program: missing_prog.clone(),
            sleeper: Sleeper::Noop,
            ..ClientConfig::default()
        };
        let err = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap_err();
        assert!(
            err.contains("export-credentials"),
            "{var} should fail closed on export-credentials, got: {err}"
        );
    }

    // Relative HOME must never trigger ./.aws/credentials lookup.
    let cfg = ClientConfig {
        env: env_map(&[
            ("HOME", "relative/home"),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ]),
        export_program: missing_prog.clone(),
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    let err = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap_err();
    assert!(err.contains("AWS_EC2_METADATA_DISABLED=true"));

    // Implicit $HOME/.aws/credentials fails closed even if IMDS is available.
    fs::create_dir_all(dir.path().join(".aws")).unwrap();
    fs::write(dir.path().join(".aws/credentials"), "[default]\n").unwrap();
    let cfg = ClientConfig {
        env: env_map(&[("HOME", dir.path().to_str().unwrap())]),
        export_program: missing_prog,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    let err = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap_err();
    assert!(err.contains("export-credentials"));
}

#[test]
fn implicit_config_only_narrow_fallthrough_vs_fail_closed() {
    let dir = TestDir::new();
    fs::create_dir_all(dir.path().join(".aws")).unwrap();
    fs::write(
        dir.path().join(".aws/config"),
        "[default]\nregion = us-west-1\n",
    )
    .unwrap();
    let home = dir.path().to_str().unwrap();

    // 1. Missing binary falls through to IMDS when only ~/.aws/config exists.
    let exp = Timestamp::from_str("2030-01-01T00:00:00Z").unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIAFALLBACK1", exp)),
        ],
        None,
    );
    let cfg = ClientConfig {
        env: env_map(&[("HOME", home)]),
        export_program: dir.path().join("missing-aws").into_os_string(),
        imds_base,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    assert!(Client::connect_with_config(test_region(), cfg, Bound::Call).is_ok());
    assert_eq!(imds_handle.join().unwrap(), 3);

    // 2. Exact AWS CLI "no credentials found" stderr falls through to IMDS.
    let no_creds = write_script(
        &dir,
        "aws-no-creds",
        "#!/bin/sh\necho 'Unable to retrieve credentials: no credentials found' >&2\nexit 1\n",
    );
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIAFALLBACK2", exp)),
        ],
        None,
    );
    let cfg = ClientConfig {
        env: env_map(&[("HOME", home)]),
        export_program: no_creds,
        imds_base,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    assert!(Client::connect_with_config(test_region(), cfg, Bound::Call).is_ok());
    assert_eq!(imds_handle.join().unwrap(), 3);

    // 3. Expired SSO / AssumeRole error fails closed without touching IMDS.
    let sso_err = write_script(
        &dir,
        "aws-sso-err",
        "#!/bin/sh\necho 'Error when retrieving token from sso: Token has expired' >&2\nexit 1\n",
    );
    let cfg = ClientConfig {
        env: env_map(&[("HOME", home), ("AWS_EC2_METADATA_DISABLED", "true")]),
        export_program: sso_err,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    let err = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap_err();
    assert!(err.contains("Token has expired"));
}

#[test]
fn export_credentials_stub_env_filtering_timeout_and_redaction() {
    let dir = TestDir::new();
    let seen_file = dir.path().join("seen.txt");
    let script = write_script(
        &dir,
        "fake-aws",
        &format!(
            "#!/bin/sh\nprintf 'ARGS:%s\\nIMDS:%s\\nUNRELATED:%s\\n' \"$*\" \
             \"$AWS_EC2_METADATA_DISABLED\" \"$UNRELATED_SECRET\" > '{}'\n\
             printf '{{\"Version\":1,\"AccessKeyId\":\"ASIAEXP\",\"SecretAccessKey\":\"SECEXP\",\
             \"SessionToken\":\"TOKEXP\",\"Expiration\":\"2030-01-01T00:00:00+00:00\"}}'\n",
            seen_file.display()
        ),
    );
    let (endpoint, recorded, server) = start_mock_server(vec![MockReply::ok_xml(STS_OK)]);
    let cfg = ClientConfig {
        env: env_map(&[
            ("AWS_PROFILE", "dev"),
            ("UNRELATED_SECRET", "must-not-leak"),
            ("AWS_ENDPOINT_URL", &endpoint),
        ]),
        export_program: script,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    let id = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    assert_eq!(id.account, "123456789012");
    server.join().unwrap();
    assert!(recorded.lock().unwrap()[0].headers["authorization"].contains("ASIAEXP"));
    let seen = fs::read_to_string(&seen_file).unwrap();
    assert!(seen.contains(
        "ARGS:configure export-credentials --format process --no-cli-pager --region us-west-1"
    ));
    assert!(seen.contains("IMDS:true"));
    assert!(seen.contains("UNRELATED:\n"));

    // Malformed JSON reports only line/column without leaking secret material.
    let bad_json = write_script(
        &dir,
        "bad-json-aws",
        "#!/bin/sh\nprintf '{\"Version\":1,\"SecretAccessKey\":\"LEAK999\", broken'\n",
    );
    let cfg = ClientConfig {
        env: env_map(&[("AWS_PROFILE", "dev")]),
        export_program: bad_json,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    let err = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap_err();
    assert!(err.contains("line") && err.contains("column") && !err.contains("LEAK999"));

    // Subprocess timeout maps to DeadlineExceeded.
    let slow = write_script(&dir, "slow-aws", "#!/bin/sh\nsleep 10\n");
    let cfg = ClientConfig {
        env: env_map(&[("AWS_PROFILE", "dev")]),
        export_program: slow,
        sleeper: Sleeper::Noop,
        ..ClientConfig::default()
    };
    let err = Client::connect_with_config(
        test_region(),
        cfg,
        Bound::By(Deadline::after(Duration::from_millis(80))),
    )
    .unwrap_err();
    assert!(err.contains("timed out"), "got: {err}");
}

#[test]
fn advisory_and_mandatory_refresh_windows_monotonic_cooldown_and_debug() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let clock = ClockSource::manual(t0);
    let exp1 = t0.checked_add(SignedDuration::from_mins(10)).unwrap();
    let exp2 = t0.checked_add(SignedDuration::from_mins(20)).unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA1", exp1)),
            // Advisory refresh fails -> keep ASIA1 and start 60s monotonic cooldown.
            ("403 Forbidden", String::new()),
            // Mandatory refresh after advancing past 9m succeeds with ASIA2.
            ("200 OK", "tok2".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA2", exp2)),
        ],
        None,
    );
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::ok_xml(STS_OK),
        MockReply::ok_xml(STS_OK),
        MockReply::ok_xml(STS_OK),
        MockReply::ok_xml(STS_OK),
    ]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: clock.clone(),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    let dbg = format!("{client:?}");
    assert!(!dbg.contains("SEC-ASIA1"));

    // 1. Fresh (< 5m elapsed): uses ASIA1.
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    // 2. Inside advisory window (6m elapsed, 4m left): attempts refresh, fails, keeps ASIA1.
    clock.advance_wall(SignedDuration::from_mins(6));
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    // 3. Still inside 60s monotonic cooldown (even if wall shifts backward): does NOT hit IMDS.
    clock.advance_monotonic(Duration::from_secs(30));
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    // 4. Inside mandatory window (9m30s elapsed, 30s left): refreshes to ASIA2.
    clock.advance_wall(SignedDuration::from_secs(210));
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();

    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 7);
    let reqs = recorded.lock().unwrap();
    assert!(reqs[0].headers["authorization"].contains("ASIA1"));
    assert!(reqs[1].headers["authorization"].contains("ASIA1"));
    assert!(reqs[2].headers["authorization"].contains("ASIA1"));
    assert!(reqs[3].headers["authorization"].contains("ASIA2"));
}

#[test]
fn non_blocking_concurrent_advisory_refresh_and_mandatory_wait_timeout() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let clock = ClockSource::manual(t0);
    let exp1 = t0.checked_add(SignedDuration::from_mins(10)).unwrap();
    let exp2 = t0.checked_add(SignedDuration::from_mins(30)).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA1", exp1)),
            ("200 OK", "tok2".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA2", exp2)),
        ],
        Some((2, Arc::clone(&barrier))),
    );
    let (endpoint, recorded, server) =
        start_mock_server(vec![MockReply::ok_xml(STS_OK), MockReply::ok_xml(STS_OK)]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: clock.clone(),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Arc::new(Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap());

    clock.advance_wall(SignedDuration::from_mins(6));
    let c1 = Arc::clone(&client);
    let t1 = thread::spawn(move || c1.sts_get_caller_identity(&STS_CALL, Bound::Call).unwrap());
    // Wait until t1 is blocked inside IMDS refresh I/O; t2 must return immediately with ASIA1
    // AND Debug must not deadlock while refresh is in progress.
    barrier.wait();
    let _ = format!("{client:?}");
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    barrier.wait();
    t1.join().unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 6);
    let auths: Vec<String> = recorded
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.headers["authorization"].clone())
        .collect();
    assert!(auths.iter().any(|a| a.contains("ASIA1")));
    assert!(auths.iter().any(|a| a.contains("ASIA2")));
}

#[test]
fn mandatory_refresh_waiter_times_out_with_deadline_exceeded() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let clock = ClockSource::manual(t0);
    let exp1 = t0.checked_add(SignedDuration::from_mins(5)).unwrap();
    let exp2 = t0.checked_add(SignedDuration::from_mins(30)).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA1", exp1)),
            ("200 OK", "tok2".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA2", exp2)),
        ],
        Some((2, Arc::clone(&barrier))),
    );
    let (endpoint, _recorded, server) = start_mock_server(vec![MockReply::ok_xml(STS_OK)]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: clock.clone(),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Arc::new(Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap());
    clock.advance_wall(SignedDuration::from_secs(270));
    let c1 = Arc::clone(&client);
    let t1 = thread::spawn(move || c1.sts_get_caller_identity(&STS_CALL, Bound::Call).unwrap());
    barrier.wait();
    let err = client
        .sts_get_caller_identity(
            &STS_CALL,
            Bound::By(Deadline::after(Duration::from_millis(50))),
        )
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::DeadlineExceeded));
    barrier.wait();
    t1.join().unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 6);
}

#[test]
fn reactive_refresh_retries_immediately_and_coalesces_expired_token() {
    let dir = TestDir::new();
    let counter = dir.path().join("count");
    let script = write_script(
        &dir,
        "rotating-aws",
        &format!(
            "#!/bin/sh\nn=0\nif [ -f '{c}' ]; then n=$(cat '{c}'); fi\nn=$((n + 1))\n\
             printf '%s' \"$n\" > '{c}'\n\
             printf '{{\"Version\":1,\"AccessKeyId\":\"ASIAV%s\",\"SecretAccessKey\":\"SECV%s\"}}' \"$n\" \"$n\"\n",
            c = counter.display()
        ),
    );
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let expired_xml = r#"<Response><Errors><Error><Code>AuthFailure</Code><Message>expired</Message></Error></Errors><RequestID>r1</RequestID></Response>"#;
    let ok_ec2 = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><reservationSet/></DescribeInstancesResponse>"#;
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::status("401 Unauthorized", expired_xml),
        MockReply::ok_xml(ok_ec2),
    ]);
    let cfg = ClientConfig {
        env: env_map(&[("AWS_PROFILE", "rotating")]),
        export_program: script,
        endpoint_override: Some(endpoint),
        sleeper: Sleeper::Record(Arc::clone(&sleeps)),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    let found = client
        .ec2_describe_instances(&EC2_DESCRIBE_CALL, &[], Bound::Call)
        .unwrap();
    assert_eq!(found.len(), 0);
    server.join().unwrap();
    // Zero backoff sleeps on reactive refresh; key rotated from ASIAV1 to ASIAV2 even without
    // an expiration timestamp.
    assert!(sleeps.lock().unwrap().is_empty());
    let reqs = recorded.lock().unwrap();
    assert!(reqs[0].headers["authorization"].contains("ASIAV1"));
    assert!(reqs[1].headers["authorization"].contains("ASIAV2"));
}

#[test]
fn clock_skew_calibrates_against_signing_time_and_retries_immediately() {
    let local_t0 = Timestamp::from_str("2026-12-09T12:20:00Z").unwrap();
    let clock = ClockSource::manual(local_t0);
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let skew_xml = r#"<ErrorResponse><Error><Code>RequestTimeTooSkewed</Code><Message>skew</Message></Error><RequestId>req1</RequestId></ErrorResponse>"#;
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::status("403 Forbidden", skew_xml)
            .with_header("Date", "Wed, 09 Dec 2026 12:00:00 GMT"),
        MockReply::ok_xml(STS_OK),
        // Simulate NTP stepping host clock back to real time (12:00:00Z); signing_time would now
        // be 11:40:00Z -> must re-calibrate against signing_time rather than locking up!
        MockReply::status("403 Forbidden", skew_xml)
            .with_header("Date", "Wed, 09 Dec 2026 12:00:00 GMT"),
        MockReply::ok_xml(STS_OK),
    ]);
    // IMDS returns credentials expiring at 12:10Z (already behind local 12:20Z, but valid in real
    // 12:00Z): initial uncalibrated discovery accepts them so the first request can calibrate.
    let exp = Timestamp::from_str("2026-12-09T12:10:00Z").unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIASKEW", exp)),
        ],
        None,
    );
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: clock.clone(),
        sleeper: Sleeper::Record(Arc::clone(&sleeps)),
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    clock.advance_wall(SignedDuration::from_mins(-20));
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 3);
    assert!(sleeps.lock().unwrap().is_empty());
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs[0].headers["x-amz-date"], "20261209T122000Z");
    assert_eq!(reqs[1].headers["x-amz-date"], "20261209T120000Z");
    assert_eq!(reqs[2].headers["x-amz-date"], "20261209T114000Z");
    assert_eq!(reqs[3].headers["x-amz-date"], "20261209T120000Z");
}

#[test]
fn mandatory_refresh_rejects_already_expired_credentials() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let clock = ClockSource::manual(t0);
    let exp1 = t0.checked_add(SignedDuration::from_mins(5)).unwrap();
    let stale_exp = t0.checked_add(SignedDuration::from_mins(4)).unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIA1", exp1)),
            ("200 OK", "tok2".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIASTALE", stale_exp)),
        ],
        None,
    );
    let (endpoint, _recorded, _server) = start_mock_server(vec![]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: clock.clone(),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    clock.advance_wall(SignedDuration::from_secs(270));
    let err = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Credentials(_)));
    assert_eq!(imds_handle.join().unwrap(), 6);
}

#[test]
fn skewed_clock_survives_attempt_one_transport_error_and_near_expiry_initial() {
    let local_t0 = Timestamp::from_str("2026-12-09T12:20:00Z").unwrap();
    let skew_xml = r#"<ErrorResponse><Error><Code>RequestTimeTooSkewed</Code><Message>skew</Message></Error><RequestId>req1</RequestId></ErrorResponse>"#;
    let exp_near = Timestamp::from_str("2026-12-09T12:20:30Z").unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIASKEW2", exp_near)),
        ],
        None,
    );
    let (endpoint, recorded, server) = start_mock_server(vec![
        // Attempt 1 hits mid-body transport reset before any HTTP response is observed.
        MockReply::ok_xml(STS_OK).truncated(10),
        MockReply::status("403 Forbidden", skew_xml)
            .with_header("Date", "Wed, 09 Dec 2026 12:00:00 GMT"),
        MockReply::ok_xml(STS_OK),
    ]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: ClockSource::manual(local_t0),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 3);
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].headers["x-amz-date"], "20261209T122000Z");
    assert_eq!(reqs[1].headers["x-amz-date"], "20261209T122000Z");
    assert_eq!(reqs[2].headers["x-amz-date"], "20261209T120000Z");
}

#[test]
fn expired_initial_credentials_on_unskewed_host_force_refresh() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let expired_xml = r#"<ErrorResponse><Error><Code>ExpiredToken</Code><Message>expired</Message></Error><RequestId>r1</RequestId></ErrorResponse>"#;
    let exp_old = Timestamp::from_str("2026-12-09T11:55:00Z").unwrap();
    let exp_new = Timestamp::from_str("2026-12-09T13:00:00Z").unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok1".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIAOLD", exp_old)),
            ("200 OK", "tok2".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIANEW", exp_new)),
        ],
        None,
    );
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::status("403 Forbidden", expired_xml)
            .with_header("Date", "Wed, 09 Dec 2026 12:00:00 GMT"),
        MockReply::ok_xml(STS_OK),
    ]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: ClockSource::manual(t0),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 6);
    let reqs = recorded.lock().unwrap();
    assert!(reqs[0].headers["authorization"].contains("ASIAOLD"));
    assert!(reqs[1].headers["authorization"].contains("ASIANEW"));
}

#[test]
fn first_2xx_response_marks_clock_calibrated() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let exp_soon = Timestamp::from_str("2026-12-09T12:00:30Z").unwrap();
    let exp_new = Timestamp::from_str("2026-12-09T13:00:00Z").unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok1".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIASOON", exp_soon)),
            ("200 OK", "tok2".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIAFRESH", exp_new)),
        ],
        None,
    );
    let (endpoint, recorded, server) =
        start_mock_server(vec![MockReply::ok_xml(STS_OK), MockReply::ok_xml(STS_OK)]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: ClockSource::manual(t0),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 6);
    let reqs = recorded.lock().unwrap();
    assert!(reqs[0].headers["authorization"].contains("ASIASOON"));
    assert!(reqs[1].headers["authorization"].contains("ASIAFRESH"));
}

#[test]
fn tight_caller_deadline_skips_advisory_refresh() {
    let t0 = Timestamp::from_str("2026-12-09T12:00:00Z").unwrap();
    let clock = ClockSource::manual(t0);
    let exp1 = t0.checked_add(SignedDuration::from_mins(10)).unwrap();
    let (imds_base, imds_handle) = start_imds_sequence(
        vec![
            ("200 OK", "tok".to_owned()),
            ("200 OK", "role".to_owned()),
            ("200 OK", imds_creds_reply("ASIACACHED", exp1)),
        ],
        None,
    );
    let (endpoint, recorded, server) = start_mock_server(vec![MockReply::ok_xml(STS_OK)]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        clock: clock.clone(),
        sleeper: Sleeper::Noop,
        imds_base,
        endpoint_override: Some(endpoint),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    clock.advance_wall(SignedDuration::from_mins(6));
    client
        .sts_get_caller_identity(
            &STS_CALL,
            Bound::By(Deadline::after(Duration::from_secs(4))),
        )
        .unwrap();
    server.join().unwrap();
    assert_eq!(imds_handle.join().unwrap(), 3);
    assert!(recorded.lock().unwrap()[0].headers["authorization"].contains("ASIACACHED"));
}
