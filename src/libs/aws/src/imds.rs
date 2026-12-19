//! EC2 instance metadata over `IMDSv2`.

use std::fmt::Display;
use std::net::Ipv4Addr;
use std::time::Duration;

use http_client::http::request::Builder;
use http_client::http::{HeaderValue, Request, Uri};
use http_client::live;
use stdx::{Context as _, Deadline};
use tls::Client;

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
        let tls = Client::web_pki();
        let token = Request::put(format!("{}/api/token", self.base))
            .header(TOKEN_TTL_HEADER, TOKEN_TTL_SECONDS);
        let raw = read(token, &tls, by)?;
        let token = Token::parse(&raw)?;
        let request = Request::get(format!("{}/meta-data/{}", self.base, item.path()))
            .header(TOKEN_HEADER, token.0);
        let body = read(request, &tls, by)?;
        let address = body.trim();
        address.parse().map_err(|_| {
            let shown = address.replace(raw.trim(), "[redacted]");
            format!(
                "the instance metadata's `{}` is `{}`, which is no IPv4 address: expected the \
                 instance's address, as EC2 assigns it",
                item.path(),
                shown.escape_debug()
            )
        })
    }
}

fn read(request: Builder, tls: &Client, by: Deadline) -> Result<String, String> {
    let request = request
        .body(Vec::new())
        .context("building the IMDSv2 request")?;
    let url = request.uri().clone();
    let left = by.remaining().ok_or_else(|| failed(&url, "timed out"))?;
    let response = live::send(request, tls, left, left).map_err(|error| failed(&url, error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(failed(&url, format_args!("status {status}")));
    }
    let mut bytes = Vec::new();
    let size = response
        .into_body()
        .copy_to(&mut bytes, MAX_BODY_BYTES + 1)
        .map_err(|error| failed(&url, error))?;
    if size > MAX_BODY_BYTES {
        return Err(failed(
            &url,
            format_args!("response exceeds {MAX_BODY_BYTES} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|_| failed(&url, "expected a UTF-8 response"))
}

fn failed(url: &Uri, error: impl Display) -> String {
    format!(
        "{url}: {error}: expected the instance metadata service to answer, as on an EC2 instance"
    )
}
