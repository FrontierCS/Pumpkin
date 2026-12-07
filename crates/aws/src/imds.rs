//! EC2 instance metadata over `IMDSv2`.

use std::net::Ipv4Addr;
use std::time::Duration;

use stdx::Deadline;
use ureq::http::{HeaderValue, StatusCode};

const BASE: &str = "http://169.254.169.254/latest";
const TOKEN_TTL_HEADER: &str = "X-aws-ec2-metadata-token-ttl-seconds";
const TOKEN_HEADER: &str = "X-aws-ec2-metadata-token";
const TOKEN_TTL_SECONDS: &str = "60";
const IMDS_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: u64 = 4 * 1024;

#[derive(Clone, Copy)]
enum Item {
    LocalIpv4,
    PublicIpv4,
}

impl Item {
    const fn path(self) -> &'static str {
        match self {
            Self::LocalIpv4 => "local-ipv4",
            Self::PublicIpv4 => "public-ipv4",
        }
    }
}

struct Token(HeaderValue);

impl Token {
    fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(
                "the instance metadata service returned an empty token: expected an IMDSv2 token"
                    .to_owned(),
            );
        }
        let mut value = HeaderValue::from_str(trimmed).map_err(|_| {
            "the instance metadata service returned a token that is not an HTTP header value: \
             expected an IMDSv2 token"
                .to_owned()
        })?;
        value.set_sensitive(true);
        Ok(Self(value))
    }
}

/// Client for EC2's instance metadata service over `IMDSv2`.
#[derive(Debug)]
pub struct Imds {
    base: String,
}

impl Imds {
    /// Client for this EC2 instance's link-local metadata endpoint.
    pub fn ec2() -> Self {
        Self::at(BASE)
    }

    /// Client targeting a custom metadata root URL.
    pub fn at(base: impl Into<String>) -> Self {
        Self { base: base.into() }
    }

    /// Private IPv4 address of the instance.
    pub fn local_ipv4(&self) -> Result<Ipv4Addr, String> {
        self.fetch(Item::LocalIpv4)
    }

    /// Public IPv4 address of the instance.
    pub fn public_ipv4(&self) -> Result<Ipv4Addr, String> {
        self.fetch(Item::PublicIpv4)
    }

    fn fetch(&self, item: Item) -> Result<Ipv4Addr, String> {
        let by = Deadline::after(IMDS_TIMEOUT);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            // Never route a link-local metadata request through a proxy from the environment.
            .proxy(None)
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        let token = token(&agent, &self.base, by)?;
        let address = read(&agent, &self.base, token, item, by)?;
        address.parse().map_err(|_| {
            format!(
                "the instance metadata's `{}` is `{}`, which is no IPv4 address: expected the \
                 instance's address, as EC2 assigns it",
                item.path(),
                address.escape_debug()
            )
        })
    }
}

fn token(agent: &ureq::Agent, base: &str, by: Deadline) -> Result<Token, String> {
    let url = format!("{base}/api/token");
    let left = by.remaining().ok_or_else(|| timed_out(&url))?;
    let mut response = agent
        .put(&url)
        .header(TOKEN_TTL_HEADER, TOKEN_TTL_SECONDS)
        .config()
        .timeout_global(Some(left))
        .build()
        .send("")
        .map_err(|error| failed(&url, &error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(refused(&url, status));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|error| failed(&url, &error))?;
    Token::parse(&body)
}

fn read(
    agent: &ureq::Agent,
    base: &str,
    token: Token,
    item: Item,
    by: Deadline,
) -> Result<String, String> {
    let url = format!("{base}/meta-data/{}", item.path());
    let left = by.remaining().ok_or_else(|| timed_out(&url))?;
    let mut response = agent
        .get(&url)
        .header(TOKEN_HEADER, token.0)
        .config()
        .timeout_global(Some(left))
        .build()
        .call()
        .map_err(|error| failed(&url, &error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(refused(&url, status));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|error| failed(&url, &error))?;
    Ok(body.trim().to_owned())
}

fn failed(url: &str, error: &ureq::Error) -> String {
    format!(
        "{url}: {error}: expected the instance metadata service to answer, as on an EC2 instance"
    )
}

fn refused(url: &str, status: StatusCode) -> String {
    format!(
        "{url}: status {status}: expected the instance metadata service to answer, as on an EC2 \
         instance"
    )
}

fn timed_out(url: &str) -> String {
    format!(
        "{url}: timed out after {IMDS_TIMEOUT:?}: expected the instance metadata service to \
         answer, as on an EC2 instance"
    )
}
