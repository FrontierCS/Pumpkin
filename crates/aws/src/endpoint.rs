//! AWS partition, endpoint, and signing-region resolution plus `AWS_ENDPOINT_URL` validation.

use std::net::Ipv6Addr;

use crate::Region;

/// An AWS service targeted by Pumpkin's native client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Ec2,
    Sts,
    Iam,
    Scheduler,
    Ssm,
}

impl Service {
    pub const fn signing_name(self) -> &'static str {
        match self {
            Self::Ec2 => "ec2",
            Self::Sts => "sts",
            Self::Iam => "iam",
            Self::Scheduler => "scheduler",
            Self::Ssm => "ssm",
        }
    }
}

/// Resolved wire endpoint and `SigV4` signing region for one service call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub base_url: String,
    pub host: String,
    pub signing_region: String,
    pub is_loopback: bool,
    pub is_http: bool,
}

/// Validated `AWS_ENDPOINT_URL` override (root-only authority, no path/query/fragment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointOverride {
    base_url: String,
    host: String,
    is_loopback: bool,
    is_http: bool,
}

impl EndpointOverride {
    /// Parses and normalizes an `AWS_ENDPOINT_URL` value, rejecting non-loopback `http://`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: must be a URL without whitespace or control \
                 characters",
                raw.escape_debug()
            ));
        }
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: missing `https://` or `http://` scheme",
                raw.escape_debug()
            ));
        };
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: scheme must be `https` or loopback `http`",
                raw.escape_debug()
            ));
        }
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.contains(['/', '?', '#', '@']) {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: custom endpoints must not contain userinfo, \
                 paths, queries, or fragments",
                raw.escape_debug()
            ));
        }
        let (host_lower, explicit_port) = parse_authority(authority, raw)?;
        let default_port = if scheme == "http" { 80 } else { 443 };
        let port = explicit_port.filter(|&port| port != default_port);
        let is_loopback = host_lower == "127.0.0.1" || host_lower == "[::1]";
        let is_http = scheme == "http";
        if is_http && !is_loopback {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: plain `http://` is allowed only for loopback IP \
                 literals `127.0.0.1` or `[::1]`",
                raw.escape_debug()
            ));
        }
        let host = match port {
            Some(port) => format!("{host_lower}:{port}"),
            None => host_lower,
        };
        let base_url = format!("{scheme}://{host}");
        Ok(Self {
            base_url,
            host,
            is_loopback,
            is_http,
        })
    }

    pub(crate) fn is_loopback(&self) -> bool {
        self.is_loopback
    }

    pub(crate) fn is_http(&self) -> bool {
        self.is_http
    }
}

fn parse_authority(authority: &str, raw: &str) -> Result<(String, Option<u16>), String> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inner, tail)) = after_open.split_once(']') else {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: unclosed IPv6 bracket",
                raw.escape_debug()
            ));
        };
        let Ok(addr) = inner.parse::<Ipv6Addr>() else {
            return Err(format!(
                "invalid AWS_ENDPOINT_URL `{}`: invalid IPv6 host literal",
                raw.escape_debug()
            ));
        };
        let port = match tail {
            "" => None,
            rest => match rest.strip_prefix(':') {
                Some(port_str) => Some(parse_port(port_str, raw)?),
                None => {
                    return Err(format!(
                        "invalid AWS_ENDPOINT_URL `{}`: unexpected characters after IPv6 host",
                        raw.escape_debug()
                    ));
                }
            },
        };
        return Ok((format!("[{addr}]"), port));
    }
    if authority.contains(['[', ']']) {
        return Err(format!(
            "invalid AWS_ENDPOINT_URL `{}`: unexpected bracket in host",
            raw.escape_debug()
        ));
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port_str)) => (host, Some(parse_port(port_str, raw)?)),
        None => (authority, None),
    };
    let host_lower = host.to_ascii_lowercase();
    let valid_host = !host_lower.is_empty()
        && !host_lower.starts_with('.')
        && host_lower
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'));
    if !valid_host {
        return Err(format!(
            "invalid AWS_ENDPOINT_URL `{}`: invalid or empty host",
            raw.escape_debug()
        ));
    }
    Ok((host_lower, port))
}

fn parse_port(port_str: &str, raw: &str) -> Result<u16, String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid AWS_ENDPOINT_URL `{}`: invalid or empty port",
            raw.escape_debug()
        ));
    }
    match port_str.parse::<u16>() {
        Ok(port) if port != 0 => Ok(port),
        _ => Err(format!(
            "invalid AWS_ENDPOINT_URL `{}`: port must be in 1..=65535",
            raw.escape_debug()
        )),
    }
}

struct Partition {
    dns_suffix: &'static str,
    iam_host: &'static str,
    iam_signing_region: &'static str,
}

fn partition_for(region: &str) -> Partition {
    if region.starts_with("us-gov-") {
        Partition {
            dns_suffix: "amazonaws.com",
            iam_host: "iam.us-gov.amazonaws.com",
            iam_signing_region: "us-gov-west-1",
        }
    } else if region.starts_with("cn-") {
        Partition {
            dns_suffix: "amazonaws.com.cn",
            iam_host: "iam.cn-north-1.amazonaws.com.cn",
            iam_signing_region: "cn-north-1",
        }
    } else if region.starts_with("us-iso-") {
        Partition {
            dns_suffix: "c2s.ic.gov",
            iam_host: "iam.us-iso-east-1.c2s.ic.gov",
            iam_signing_region: "us-iso-east-1",
        }
    } else if region.starts_with("us-isob-") {
        Partition {
            dns_suffix: "sc2s.sgov.gov",
            iam_host: "iam.us-isob-east-1.sc2s.sgov.gov",
            iam_signing_region: "us-isob-east-1",
        }
    } else if region.starts_with("eu-isoe-") {
        Partition {
            dns_suffix: "cloud.adc-e.uk",
            iam_host: "iam.eu-isoe-west-1.cloud.adc-e.uk",
            iam_signing_region: "eu-isoe-west-1",
        }
    } else if region.starts_with("us-isof-") {
        Partition {
            dns_suffix: "csp.hci.ic.gov",
            iam_host: "iam.us-isof-south-1.csp.hci.ic.gov",
            iam_signing_region: "us-isof-south-1",
        }
    } else if region.starts_with("eusc-") {
        Partition {
            dns_suffix: "amazonaws.eu",
            iam_host: "iam.eusc-de-east-1.amazonaws.eu",
            iam_signing_region: "eusc-de-east-1",
        }
    } else {
        Partition {
            dns_suffix: "amazonaws.com",
            iam_host: "iam.amazonaws.com",
            iam_signing_region: "us-east-1",
        }
    }
}

/// Resolves the wire endpoint and `SigV4` signing region for `service` in `region`.
pub fn resolve(
    service: Service,
    region: &Region,
    override_url: Option<&EndpointOverride>,
) -> Endpoint {
    let partition = partition_for(region.as_str());
    let signing_region = match service {
        Service::Iam => partition.iam_signing_region.to_owned(),
        Service::Ec2 | Service::Sts | Service::Scheduler | Service::Ssm => {
            region.as_str().to_owned()
        }
    };
    if let Some(custom) = override_url {
        return Endpoint {
            base_url: custom.base_url.clone(),
            host: custom.host.clone(),
            signing_region,
            is_loopback: custom.is_loopback,
            is_http: custom.is_http,
        };
    }
    let host = match service {
        Service::Iam => partition.iam_host.to_owned(),
        Service::Ec2 | Service::Sts | Service::Scheduler | Service::Ssm => {
            format!(
                "{}.{}.{}",
                service.signing_name(),
                region.as_str(),
                partition.dns_suffix
            )
        }
    };
    Endpoint {
        base_url: format!("https://{host}"),
        host,
        signing_region,
        is_loopback: false,
        is_http: false,
    }
}
