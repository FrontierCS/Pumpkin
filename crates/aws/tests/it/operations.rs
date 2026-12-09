//! Loopback mock-server tests for all 12 AWS operations, pagination, limits, retries, error
//! envelopes, and `AWS_CA_BUNDLE` TLS root precedence.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, thread};

use aws::ec2::{Filter, InstanceState, RunInstances, TagSpecification};
use aws::iam::{Allow, Call, Filling, Resource, Simulation, simulate};
use aws::scheduler::{CreateSchedule, DeleteOutcome};
use aws::{Bound, Client, ClientConfig, Env, ErrorKind, Operation, Sleeper};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rcgen::{CertificateParams, KeyPair, SanType};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use stdx::Deadline;
use test_support::TestDir;

use super::{MockReply, start_mock_server, test_creds, test_region};

static STS_CALL: Call = Call::open(Operation::StsGetCallerIdentity);
static RUN_CALL: Call = Call::open(Operation::Ec2RunInstances);
static DESCRIBE_CALL: Call = Call::open(Operation::Ec2DescribeInstances);
static TERMINATE_CALL: Call = Call::open(Operation::Ec2TerminateInstances);
static START_CALL: Call = Call::open(Operation::Ec2StartInstances);
static CONSOLE_CALL: Call = Call::open(Operation::Ec2GetConsoleOutput);
static TEMPLATES_CALL: Call = Call::open(Operation::Ec2DescribeLaunchTemplateVersions);
static CREATE_SCHED_CALL: Call = Call::open(Operation::SchedulerCreateSchedule);
static DELETE_SCHED_CALL: Call = Call::open(Operation::SchedulerDeleteSchedule);
static SSM_CALL: Call = Call::open(Operation::SsmGetParameter);
static PROFILE_CALL: Call = Call::open(Operation::IamGetInstanceProfile);
static SIMULATE_CALL: Call = Call::open(Operation::IamSimulatePrincipalPolicy);

const STS_OK: &str = r#"<GetCallerIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <GetCallerIdentityResult>
    <Arn>arn:aws:sts::123456789012:assumed-role/controller/i-01</Arn>
    <Account>123456789012</Account>
  </GetCallerIdentityResult>
</GetCallerIdentityResponse>"#;

#[test]
fn sts_and_ec2_run_instances_wire_contracts() {
    let run_xml = r#"<RunInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <instancesSet><item><instanceId>i-0123456789abcdef0</instanceId></item></instancesSet>
    </RunInstancesResponse>"#;
    let (endpoint, recorded, server) =
        start_mock_server(vec![MockReply::ok_xml(STS_OK), MockReply::ok_xml(run_xml)]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();

    let id = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    assert_eq!(id.account, "123456789012");

    let tags = [("pumpkin:run", "r1"), ("Name", "r1.agent")];
    let specs = [
        TagSpecification {
            resource_type: "instance",
            tags: &tags,
        },
        TagSpecification {
            resource_type: "volume",
            tags: &tags,
        },
    ];
    let launched = client
        .ec2_run_instances(
            &RUN_CALL,
            &RunInstances {
                launch_template_id: "lt-0123456789abcdef0",
                launch_template_version: 2,
                user_data: "#!/bin/sh\necho hi\n",
                client_token: "tok-1234567890",
                tag_specifications: &specs,
            },
            Bound::Call,
        )
        .unwrap();
    assert_eq!(launched, "i-0123456789abcdef0");
    server.join().unwrap();

    let reqs = recorded.lock().unwrap();
    let run_body = String::from_utf8_lossy(&reqs[1].body);
    assert!(run_body.contains("Action=RunInstances"));
    assert!(run_body.contains("MinCount=1&MaxCount=1"));
    assert!(run_body.contains("MetadataOptions.HttpTokens=required"));
    assert!(run_body.contains("ClientToken=tok-1234567890"));
    assert!(run_body.contains("TagSpecification.2.ResourceType=volume"));
}

#[test]
fn ec2_terminate_start_and_console_wire_contracts() {
    let term_xml = r#"<TerminateInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <instancesSet><item><instanceId>i-0123456789abcdef0</instanceId></item></instancesSet>
    </TerminateInstancesResponse>"#;
    let start_xml = r#"<StartInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <instancesSet><item><instanceId>i-0123456789abcdef0</instanceId></item></instancesSet>
    </StartInstancesResponse>"#;
    let console_xml = format!(
        r#"<GetConsoleOutputResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
          <output>{}</output>
        </GetConsoleOutputResponse>"#,
        STANDARD.encode([b'o', b'k', b' ', 0xff, b'\n'])
    );
    let console_empty =
        r#"<GetConsoleOutputResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"/>"#;

    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::ok_xml(term_xml),
        MockReply::ok_xml(start_xml),
        MockReply::ok_xml(console_xml),
        MockReply::ok_xml(console_empty),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();

    // Empty slices skip HTTP completely.
    client
        .ec2_terminate_instances(&TERMINATE_CALL, &[], Bound::Call)
        .unwrap();
    client
        .ec2_start_instances(&START_CALL, &[], Bound::Call)
        .unwrap();
    client
        .ec2_terminate_instances(&TERMINATE_CALL, &["i-1", "i-2"], Bound::Call)
        .unwrap();
    client
        .ec2_start_instances(&START_CALL, &["i-1"], Bound::Call)
        .unwrap();
    assert_eq!(
        client
            .ec2_get_console_output(&CONSOLE_CALL, "i-1", Bound::Call)
            .unwrap(),
        "ok \u{fffd}\n"
    );
    assert_eq!(
        client
            .ec2_get_console_output(&CONSOLE_CALL, "i-1", Bound::Call)
            .unwrap(),
        ""
    );
    server.join().unwrap();
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    assert!(String::from_utf8_lossy(&reqs[0].body).contains("InstanceId.1=i-1&InstanceId.2=i-2"));
    assert!(String::from_utf8_lossy(&reqs[2].body).contains("Latest=true"));
}

#[test]
fn ec2_describe_instances_pagination_and_empty_page() {
    let page1 = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <reservationSet/>
      <nextToken>tok-2</nextToken>
    </DescribeInstancesResponse>"#;
    let page2 = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <reservationSet><item><instancesSet><item>
        <instanceId>i-0123456789abcdef0</instanceId>
        <instanceState><code>16</code><name>running</name></instanceState>
        <launchTime>2026-12-09T12:00:00.000Z</launchTime>
        <privateIpAddress>10.0.1.5</privateIpAddress>
        <ipAddress>203.0.113.7</ipAddress>
        <iamInstanceProfile><arn>arn:aws:iam::123456789012:instance-profile/ctrl</arn></iamInstanceProfile>
        <tagSet>
          <item><key>pumpkin:run</key><value>run-1</value></item>
          <item><key>empty</key><value/></item>
        </tagSet>
      </item></instancesSet></item></reservationSet>
    </DescribeInstancesResponse>"#;
    let (endpoint, recorded, server) =
        start_mock_server(vec![MockReply::ok_xml(page1), MockReply::ok_xml(page2)]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    let list = client
        .ec2_describe_instances(
            &DESCRIBE_CALL,
            &[Filter {
                name: "tag:pumpkin:run",
                values: &["run-1"],
            }],
            Bound::Call,
        )
        .unwrap();
    server.join().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].state, InstanceState::Running);
    assert_eq!(
        list[0].public_ip_address,
        Some(Ipv4Addr::new(203, 0, 113, 7))
    );
    assert_eq!(list[0].tags[1].value, "");
    let reqs = recorded.lock().unwrap();
    assert!(!String::from_utf8_lossy(&reqs[0].body).contains("MaxResults"));
    assert!(String::from_utf8_lossy(&reqs[1].body).contains("NextToken=tok-2"));
}

#[test]
fn ec2_describe_instances_rejects_bad_filters_ips_and_tokens() {
    let bad_ip = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <reservationSet><item><instancesSet><item>
        <instanceId>i-1</instanceId>
        <instanceState><name>running</name></instanceState>
        <ipAddress>not-an-ip</ipAddress>
      </item></instancesSet></item></reservationSet>
    </DescribeInstancesResponse>"#;
    let ws_token = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <reservationSet/><nextToken>   </nextToken>
    </DescribeInstancesResponse>"#;
    let (endpoint, _, server) =
        start_mock_server(vec![MockReply::ok_xml(bad_ip), MockReply::ok_xml(ws_token)]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    let empty_filter = Filter {
        name: "instance-id",
        values: &[],
    };
    assert!(matches!(
        client
            .ec2_describe_instances(&DESCRIBE_CALL, &[empty_filter], Bound::Call)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest(_)
    ));
    for _ in 0..2 {
        assert!(matches!(
            client
                .ec2_describe_instances(&DESCRIBE_CALL, &[], Bound::Call)
                .unwrap_err()
                .kind,
            ErrorKind::Decode(_)
        ));
    }
    server.join().unwrap();
}

#[test]
fn scheduler_wire_contracts_and_validation() {
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::ok_json(
            r#"{"ScheduleArn":"arn:aws:scheduler:us-west-1:123456789012:schedule/g/n"}"#,
        ),
        MockReply::status("200 OK", ""),
        MockReply::status("404 Not Found", "").with_header(
            "x-amzn-errortype",
            "ResourceNotFoundException:http://internal",
        ),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    for bad in [".", "..", "a/b", &"x".repeat(65)] {
        assert!(matches!(
            client
                .scheduler_delete_schedule(&DELETE_SCHED_CALL, "g", bad, Bound::Call)
                .unwrap_err()
                .kind,
            ErrorKind::InvalidRequest(_)
        ));
    }
    client
        .scheduler_create_schedule(
            &CREATE_SCHED_CALL,
            &CreateSchedule {
                group: "pumpkin",
                name: "run.i-01",
                schedule_expression: "at(2026-12-09T14:00:00)",
                timezone: "UTC",
                target_arn: "arn:aws:scheduler:::aws-sdk:ec2:terminateInstances",
                target_role_arn: "arn:aws:iam::123456789012:role/timer",
                target_input: r#"{"InstanceIds":["i-01"]}"#,
                client_token: "tok_abc-123",
            },
            Bound::Call,
        )
        .unwrap();
    let del1 = client
        .scheduler_delete_schedule(&DELETE_SCHED_CALL, "pumpkin", "run.i-01", Bound::Call)
        .unwrap();
    let del2 = client
        .scheduler_delete_schedule(&DELETE_SCHED_CALL, "pumpkin", "run.i-01", Bound::Call)
        .unwrap();
    server.join().unwrap();
    assert_eq!(
        (del1, del2),
        (DeleteOutcome::Deleted, DeleteOutcome::NotFound)
    );
    let reqs = recorded.lock().unwrap();
    assert!(reqs[0].method == "POST" && reqs[0].target == "/schedules/run.i-01");
    for req in [&reqs[1], &reqs[2]] {
        assert_eq!(req.method, "DELETE");
        let (path, query) = req.target.split_once('?').expect("delete query");
        assert_eq!(path, "/schedules/run.i-01");
        let params: Vec<(&str, &str)> =
            query.split('&').filter_map(|p| p.split_once('=')).collect();
        assert!(params.contains(&("groupName", "pumpkin")));
        let token = params
            .iter()
            .find_map(|&(k, v)| (k == "clientToken").then_some(v))
            .expect("clientToken query param");
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    assert_ne!(reqs[1].target, reqs[2].target);
}

#[test]
fn ssm_and_launch_template_versions_wire_contracts() {
    let lt_xml = r#"<DescribeLaunchTemplateVersionsResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <launchTemplateVersionSet><item>
        <launchTemplateData>
          <instanceType>c6a.4xlarge</instanceType>
          <iamInstanceProfile><name>pumpkin-sandbox</name></iamInstanceProfile>
        </launchTemplateData>
      </item></launchTemplateVersionSet>
    </DescribeLaunchTemplateVersionsResponse>"#;
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::ok_xml(lt_xml),
        MockReply::ok_json(r#"{"Parameter":{"Value":"hello = true"}}"#),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    let versions = client
        .ec2_describe_launch_template_versions(
            &TEMPLATES_CALL,
            "lt-0123456789abcdef0",
            3,
            Bound::Call,
        )
        .unwrap();
    assert_eq!(versions[0].instance_type.as_deref(), Some("c6a.4xlarge"));
    assert_eq!(
        client
            .ssm_get_parameter(&SSM_CALL, "/pumpkin/settings", Bound::Call)
            .unwrap(),
        "hello = true"
    );
    server.join().unwrap();
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs[1].headers["x-amz-target"], "AmazonSSM.GetParameter");
}

#[test]
fn iam_profile_and_paginated_simulate_principal_policy_wire_contracts() {
    let profile_xml = r#"<GetInstanceProfileResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
      <GetInstanceProfileResult><InstanceProfile>
        <Arn>arn:aws:iam::123456789012:instance-profile/pumpkin-controller</Arn>
        <Roles><member><Arn>arn:aws:iam::123456789012:role/pumpkin-controller</Arn></member></Roles>
      </InstanceProfile></GetInstanceProfileResult>
    </GetInstanceProfileResponse>"#;
    let sim1 = r#"<SimulatePrincipalPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
      <SimulatePrincipalPolicyResult>
        <EvaluationResults><member>
          <EvalActionName>ec2:DescribeInstances</EvalActionName>
          <EvalDecision>allowed</EvalDecision>
        </member></EvaluationResults>
        <IsTruncated>true</IsTruncated>
        <Marker>m-2</Marker>
      </SimulatePrincipalPolicyResult>
    </SimulatePrincipalPolicyResponse>"#;
    let sim2 = r#"<SimulatePrincipalPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
      <SimulatePrincipalPolicyResult>
        <EvaluationResults><member>
          <EvalActionName>ec2:RunInstances</EvalActionName>
          <EvalDecision>implicitDeny</EvalDecision>
        </member></EvaluationResults>
        <IsTruncated>false</IsTruncated>
      </SimulatePrincipalPolicyResult>
    </SimulatePrincipalPolicyResponse>"#;

    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::ok_xml(profile_xml),
        MockReply::ok_xml(sim1),
        MockReply::ok_xml(sim2),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();

    let profile = client
        .iam_get_instance_profile(&PROFILE_CALL, "pumpkin-controller", Bound::Call)
        .unwrap();
    assert_eq!(profile.roles.len(), 1);

    let allow = Allow::new(
        &["ec2:DescribeInstances", "ec2:RunInstances"],
        &[Resource::Any],
    );
    let filling = Filling::new("aws", "us-west-1", "123456789012");
    let (simulations, _) = Simulation::of(&[&allow], &filling);
    let denied = simulate(
        &client,
        &SIMULATE_CALL,
        "arn:aws:iam::123456789012:role/r",
        simulations.iter().next().unwrap(),
    )
    .unwrap();
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].action, "ec2:RunInstances");
    assert_eq!(denied[0].resource, "");
    server.join().unwrap();

    let reqs = recorded.lock().unwrap();
    assert!(reqs[0].headers["authorization"].contains("/us-east-1/iam/aws4_request"));
    assert!(String::from_utf8_lossy(&reqs[2].body).contains("Marker=m-2"));
}

#[test]
fn retries_throttling_5xx_mid_body_reset_oversized_502_and_retry_after() {
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let big_html = "<html>502 Bad Gateway ".repeat(5_000);
    assert!(big_html.len() > 64 * 1024);
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::status(
            "400 Bad Request",
            r#"<Response><Errors><Error><Code>RequestLimitExceeded</Code></Error></Errors></Response>"#,
        )
        .with_header("Retry-After", "5"),
        MockReply::status("429 Too Many Requests", "{}")
            .with_header("x-amzn-errortype", "ThrottlingException")
            .with_header("Retry-After", "-10"),
        MockReply::status("502 Bad Gateway", big_html),
        // Mid-body TCP reset on a 200 response must retry cleanly.
        MockReply::ok_xml(STS_OK).truncated(20),
        MockReply::ok_xml(STS_OK),
    ]);
    let cfg = ClientConfig {
        env: Env::Map(BTreeMap::new()),
        sleeper: Sleeper::Record(Arc::clone(&sleeps)),
        endpoint_override: Some(endpoint),
        static_credentials: Some(test_creds()),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    let id = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    assert_eq!(id.account, "123456789012");
    server.join().unwrap();
    assert_eq!(recorded.lock().unwrap().len(), 5);
    let recorded_sleeps = sleeps.lock().unwrap();
    assert_eq!(recorded_sleeps.len(), 4);
    assert!(recorded_sleeps[0] >= Duration::from_secs(5));
    assert!(recorded_sleeps[0] <= Duration::from_secs(20));
}

#[test]
fn fail_closed_envelopes_pagination_guards_and_error_parsing() {
    let utf8_html = format!("{}ééé", "x".repeat(511));
    let (endpoint, recorded, server) = start_mock_server(vec![
        MockReply::status("200 OK", "<html>captive portal</html>"),
        MockReply::status(
            "403 Forbidden",
            r#"<Response><Errors><Error><Code>UnauthorizedOperation</Code></Error></Errors></Response>"#,
        ),
        MockReply::status(
            "400 Bad Request",
            r#"{"__type":"com.amazonaws.ssm#ParameterNotFound:extra"}"#,
        ),
        MockReply::status("400 Bad Request", utf8_html),
        MockReply::ok_xml(
            r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><reservationSet/><nextToken>dup</nextToken></DescribeInstancesResponse>"#,
        ),
        MockReply::ok_xml(
            r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><reservationSet/><nextToken>dup</nextToken></DescribeInstancesResponse>"#,
        ),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();

    // 200 HTML rejected.
    assert!(matches!(
        client
            .sts_get_caller_identity(&STS_CALL, Bound::Call)
            .unwrap_err()
            .kind,
        ErrorKind::Decode(_)
    ));
    // Non-retryable 403 fails on attempt 1 and is isolatable.
    let err = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap_err();
    assert!(err.is_code("UnauthorizedOperation") && err.is_isolatable_client_error());
    // JSON 1.1 `__type` strips `:` before `#`.
    let err = client
        .ssm_get_parameter(&SSM_CALL, "/missing", Bound::Call)
        .unwrap_err();
    assert!(err.is_code("ParameterNotFound"));
    // Multi-byte UTF-8 non-JSON 400 body truncates safely at floor_char_boundary(512).
    let err = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Http { status: 400, .. }));
    // Repeated continuation token fails closed with Decode.
    let err = client
        .ec2_describe_instances(&DESCRIBE_CALL, &[], Bound::Call)
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Decode(_)));
    // Already-expired deadline returns DeadlineExceeded without hitting the network.
    let err = client
        .sts_get_caller_identity(&STS_CALL, Bound::By(Deadline::after(Duration::ZERO)))
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::DeadlineExceeded));
    server.join().unwrap();
    assert_eq!(recorded.lock().unwrap().len(), 6);
}

#[test]
fn pagination_limits_truncated_without_marker_and_response_size_boundary() {
    // Missing marker with IsTruncated=true fails closed.
    let truncated_no_marker = r#"<SimulatePrincipalPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
      <SimulatePrincipalPolicyResult>
        <EvaluationResults/>
        <IsTruncated>true</IsTruncated>
      </SimulatePrincipalPolicyResult>
    </SimulatePrincipalPolicyResponse>"#;
    let two_instances = r#"<RunInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <instancesSet>
        <item><instanceId>i-0123456789abcdef0</instanceId></item>
        <item><instanceId>i-0123456789abcdef1</instanceId></item>
      </instancesSet>
    </RunInstancesResponse>"#;
    let (endpoint, _, server) = start_mock_server(vec![
        MockReply::ok_xml(truncated_no_marker),
        MockReply::ok_xml(two_instances),
        MockReply::status("200 OK", "<html>not json</html>"),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();

    let allow = Allow::new(&["ec2:DescribeInstances"], &[Resource::Any]);
    let filling = Filling::new("aws", "us-west-1", "123456789012");
    let (simulations, _) = Simulation::of(&[&allow], &filling);
    let err = simulate(
        &client,
        &SIMULATE_CALL,
        "arn:aws:iam::123456789012:role/r",
        simulations.iter().next().unwrap(),
    )
    .unwrap_err();
    assert!(err.contains("Marker"), "got: {err}");

    let err = client
        .ec2_run_instances(
            &RUN_CALL,
            &RunInstances {
                launch_template_id: "lt-0123456789abcdef0",
                launch_template_version: 1,
                user_data: "",
                client_token: "tok-1",
                tag_specifications: &[],
            },
            Bound::Call,
        )
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Decode(_)));

    let err = client
        .scheduler_delete_schedule(&DELETE_SCHED_CALL, "pumpkin", "sched", Bound::Call)
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Decode(_)));
    server.join().unwrap();
}

#[test]
fn response_size_limit_accepts_exact_16mib_and_rejects_16mib_plus_one() {
    let prefix = r#"<GetCallerIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/"><GetCallerIdentityResult><Arn>arn:aws:iam::123456789012:root</Arn><Account>123456789012</Account></GetCallerIdentityResult><!--"#;
    let suffix = "-->\n</GetCallerIdentityResponse>";
    let max_bytes: usize = 16 * 1024 * 1024;
    let pad = max_bytes - prefix.len() - suffix.len();
    let mut exact = String::with_capacity(max_bytes);
    exact.push_str(prefix);
    exact.extend(std::iter::repeat_n('a', pad));
    exact.push_str(suffix);
    assert_eq!(exact.len(), max_bytes);

    let mut over = String::with_capacity(max_bytes + 1);
    over.push_str(prefix);
    over.extend(std::iter::repeat_n('a', pad + 1));
    over.push_str(suffix);
    assert_eq!(over.len(), max_bytes + 1);

    let (endpoint, _, server) =
        start_mock_server(vec![MockReply::ok_xml(exact), MockReply::ok_xml(over)]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    assert_eq!(
        client
            .sts_get_caller_identity(&STS_CALL, Bound::Call)
            .unwrap()
            .account,
        "123456789012"
    );
    let err = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Decode(_)));
    server.join().unwrap();
}

#[test]
fn aws_ca_bundle_takes_precedence_over_ssl_cert_file_over_loopback_https() {
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::IpAddress(Ipv4Addr::LOCALHOST.into())];
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let cert_pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        STANDARD.encode(cert_der.as_ref())
    );
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));

    let tls_cfg = Arc::new(
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(tls_cfg).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let mut buf = [0_u8; 4096];
        let _ = tls.read(&mut buf);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{STS_OK}",
            STS_OK.len()
        );
        let _ = tls.write_all(reply.as_bytes());
        let _ = tls.flush();
    });

    let dir = TestDir::new();
    let ca_bundle = dir.path().join("aws-ca.pem");
    fs::write(&ca_bundle, cert_pem).unwrap();
    let bad_ssl = dir.path().join("missing-ssl.pem");

    let mut env_map = BTreeMap::new();
    env_map.insert("AWS_CA_BUNDLE".to_owned(), ca_bundle.into_os_string());
    env_map.insert("SSL_CERT_FILE".to_owned(), bad_ssl.into_os_string());
    env_map.insert(
        "HTTPS_PROXY".to_owned(),
        OsString::from("http://192.0.2.1:9"),
    );
    let cfg = ClientConfig {
        env: Env::Map(env_map),
        sleeper: Sleeper::Noop,
        endpoint_override: Some(format!("https://{addr}")),
        static_credentials: Some(test_creds()),
        ..ClientConfig::default()
    };
    let client = Client::connect_with_config(test_region(), cfg, Bound::Call).unwrap();
    let id = client
        .sts_get_caller_identity(&STS_CALL, Bound::Call)
        .unwrap();
    assert_eq!(id.account, "123456789012");
    server.join().unwrap();
}

#[test]
fn simulate_requires_evaluation_results_element() {
    let missing_evals = r#"<SimulatePrincipalPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
      <SimulatePrincipalPolicyResult><IsTruncated>false</IsTruncated></SimulatePrincipalPolicyResult>
    </SimulatePrincipalPolicyResponse>"#;
    let empty_evals = r#"<SimulatePrincipalPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
      <SimulatePrincipalPolicyResult><EvaluationResults/><IsTruncated>false</IsTruncated></SimulatePrincipalPolicyResult>
    </SimulatePrincipalPolicyResponse>"#;
    let (endpoint, _, server) = start_mock_server(vec![
        MockReply::ok_xml(missing_evals),
        MockReply::ok_xml(empty_evals),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    let allow = Allow::new(&["ec2:DescribeInstances"], &[Resource::Any]);
    let filling = Filling::new("aws", "us-west-1", "123456789012");
    let (simulations, _) = Simulation::of(&[&allow], &filling);
    let sim = simulations.iter().next().unwrap();

    let err = simulate(
        &client,
        &SIMULATE_CALL,
        "arn:aws:iam::123456789012:role/r",
        sim,
    )
    .unwrap_err();
    assert!(err.contains("EvaluationResults"), "got: {err}");
    assert!(
        simulate(
            &client,
            &SIMULATE_CALL,
            "arn:aws:iam::123456789012:role/r",
            sim,
        )
        .unwrap()
        .is_empty()
    );
    server.join().unwrap();
}

#[test]
fn ec2_terminate_requires_instances_set_trimmed_ipv4_and_invalid_request() {
    let term_missing_set =
        r#"<TerminateInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"/>"#;
    let padded_ip = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
      <reservationSet><item><instancesSet><item>
        <instanceId>i-1</instanceId>
        <instanceState><name>running</name></instanceState>
        <privateIpAddress> 10.0.1.5 </privateIpAddress>
        <ipAddress>   </ipAddress>
      </item></instancesSet></item></reservationSet>
    </DescribeInstancesResponse>"#;
    let (endpoint, _, server) = start_mock_server(vec![
        MockReply::ok_xml(term_missing_set),
        MockReply::ok_xml(padded_ip),
    ]);
    let client = Client::for_testing(test_region(), endpoint, test_creds()).unwrap();
    let err = client
        .ec2_terminate_instances(&TERMINATE_CALL, &["i-1"], Bound::Call)
        .unwrap_err();
    assert!(matches!(err.kind, ErrorKind::Decode(_)));
    let listed = client
        .ec2_describe_instances(&DESCRIBE_CALL, &[], Bound::Call)
        .unwrap();
    assert_eq!(
        listed[0].private_ip_address,
        Some(Ipv4Addr::new(10, 0, 1, 5))
    );
    assert_eq!(listed[0].public_ip_address, None);
    let bad_run = client
        .ec2_run_instances(
            &RUN_CALL,
            &RunInstances {
                launch_template_id: "lt-0123456789abcdef0",
                launch_template_version: 1,
                user_data: "",
                client_token: "bad token",
                tag_specifications: &[],
            },
            Bound::Call,
        )
        .unwrap_err();
    assert!(matches!(bad_run.kind, ErrorKind::InvalidRequest(_)));
    server.join().unwrap();
}
