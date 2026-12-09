//! Partition endpoint/signing-region resolution and `AWS_ENDPOINT_URL` validation tests.

use aws::Region;
use aws::endpoint::{EndpointOverride, Service, resolve};

const PARTITIONS: &[(&str, &str, &str, &str)] = &[
    (
        "us-west-1",
        "amazonaws.com",
        "iam.amazonaws.com",
        "us-east-1",
    ),
    (
        "us-gov-west-1",
        "amazonaws.com",
        "iam.us-gov.amazonaws.com",
        "us-gov-west-1",
    ),
    (
        "cn-north-1",
        "amazonaws.com.cn",
        "iam.cn-north-1.amazonaws.com.cn",
        "cn-north-1",
    ),
    (
        "us-iso-east-1",
        "c2s.ic.gov",
        "iam.us-iso-east-1.c2s.ic.gov",
        "us-iso-east-1",
    ),
    (
        "us-isob-east-1",
        "sc2s.sgov.gov",
        "iam.us-isob-east-1.sc2s.sgov.gov",
        "us-isob-east-1",
    ),
    (
        "eu-isoe-west-1",
        "cloud.adc-e.uk",
        "iam.eu-isoe-west-1.cloud.adc-e.uk",
        "eu-isoe-west-1",
    ),
    (
        "us-isof-south-1",
        "csp.hci.ic.gov",
        "iam.us-isof-south-1.csp.hci.ic.gov",
        "us-isof-south-1",
    ),
    (
        "eusc-de-east-1",
        "amazonaws.eu",
        "iam.eusc-de-east-1.amazonaws.eu",
        "eusc-de-east-1",
    ),
];

const VALID_OVERRIDES: &[(&str, &str, &str, bool, bool)] = &[
    (
        "HTTPS://Proxy.Example.COM:443/",
        "https://proxy.example.com",
        "proxy.example.com",
        false,
        false,
    ),
    (
        "https://proxy.example.com:8443",
        "https://proxy.example.com:8443",
        "proxy.example.com:8443",
        false,
        false,
    ),
    (
        "HTTP://127.0.0.1:80/",
        "http://127.0.0.1",
        "127.0.0.1",
        true,
        true,
    ),
    (
        "http://127.0.0.1:4566/",
        "http://127.0.0.1:4566",
        "127.0.0.1:4566",
        true,
        true,
    ),
    (
        "http://[::1]:4566",
        "http://[::1]:4566",
        "[::1]:4566",
        true,
        true,
    ),
    (
        "http://[0::1]:4566",
        "http://[::1]:4566",
        "[::1]:4566",
        true,
        true,
    ),
    (
        "http://[0:0:0:0:0:0:0:1]:80/",
        "http://[::1]",
        "[::1]",
        true,
        true,
    ),
    (
        "https://[::1]:8443/",
        "https://[::1]:8443",
        "[::1]:8443",
        true,
        false,
    ),
    ("HTTPS://[::1]:443", "https://[::1]", "[::1]", true, false),
];

#[test]
fn resolves_all_eight_partitions_and_five_services() {
    for &(region_str, suffix, iam_host, iam_sign_region) in PARTITIONS {
        let region = Region::try_from(region_str.to_owned()).unwrap();
        for (svc, prefix) in [
            (Service::Ec2, "ec2"),
            (Service::Sts, "sts"),
            (Service::Scheduler, "scheduler"),
            (Service::Ssm, "ssm"),
        ] {
            let ep = resolve(svc, &region, None);
            let host = format!("{prefix}.{region_str}.{suffix}");
            assert_eq!(ep.host, host);
            assert_eq!(ep.base_url, format!("https://{host}"));
            assert_eq!(ep.signing_region, region_str);
            assert!(!ep.is_loopback && !ep.is_http);
        }
        let iam = resolve(Service::Iam, &region, None);
        assert_eq!(iam.host, iam_host);
        assert_eq!(iam.base_url, format!("https://{iam_host}"));
        assert_eq!(iam.signing_region, iam_sign_region);
    }
}

#[test]
fn normalizes_valid_endpoint_overrides() {
    let region = Region::try_from("cn-north-1".to_owned()).unwrap();
    for &(raw, base_url, host, loopback, http) in VALID_OVERRIDES {
        let parsed = EndpointOverride::parse(raw).unwrap();
        let iam = resolve(Service::Iam, &region, Some(&parsed));
        assert_eq!(iam.base_url, base_url, "{raw}");
        assert_eq!(iam.host, host, "{raw}");
        assert_eq!(iam.is_loopback, loopback, "{raw}");
        assert_eq!(iam.is_http, http, "{raw}");
        assert_eq!(iam.signing_region, "cn-north-1", "{raw}");
        assert_eq!(
            resolve(Service::Ec2, &region, Some(&parsed)).signing_region,
            "cn-north-1"
        );
    }
}

#[test]
fn rejects_invalid_endpoint_overrides() {
    let invalid = [
        "",
        "http://example.com",
        "http://localhost:8080",
        "ftp://127.0.0.1:8080",
        "https://",
        "http://:8080",
        "https://host:",
        "http://[::1]:",
        "https://host:0",
        "http://127.0.0.1:0",
        "https://host//",
        "https://host/v1",
        "https://user:pass@host",
        "https://host?a=1",
        "https://host#frag",
        "https://host\n",
        " https://host",
        "https://[::1",
        "https://[not-ipv6]:8080",
    ];
    for raw in invalid {
        assert!(
            EndpointOverride::parse(raw).is_err(),
            "expected rejection for `{raw}`"
        );
    }
}
