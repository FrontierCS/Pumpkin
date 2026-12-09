//! EC2 instance metadata over `IMDSv2` for instance addresses and IAM role credentials.

use std::net::Ipv4Addr;
use std::str::FromStr as _;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::Value;
use stdx::Deadline;
use ureq::http::{HeaderValue, StatusCode};

use crate::credentials::{CredentialError, Credentials};
use crate::query::encode_component;
use crate::transport::Sleeper;

pub(crate) const BASE: &str = "http://169.254.169.254/latest";
const TOKEN_TTL_HEADER: &str = "X-aws-ec2-metadata-token-ttl-seconds";
const TOKEN_HEADER: &str = "X-aws-ec2-metadata-token";
const TOKEN_TTL_SECONDS: &str = "60";
const IMDS_TIMEOUT: Duration = Duration::from_secs(10);
const IMDS_CREDENTIALS_TIMEOUT: Duration = Duration::from_secs(3);
const IMDS_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_BODY_BYTES: u64 = 4 * 1024;
const MAX_IMDS_CREDENTIAL_BYTES: u64 = 16 * 1024;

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

#[derive(Clone, Copy)]
struct ImdsDeadline {
    caller: Deadline,
    sub: Deadline,
    sub_timeout: Duration,
}

impl ImdsDeadline {
    fn remaining(self, url: &str) -> Result<Duration, StepError> {
        self.sub
            .remaining()
            .ok_or_else(|| StepError::Fatal(self.timeout_error(url)))
    }

    fn timeout_error(self, url: &str) -> CredentialError {
        if self.caller.remaining().is_none() {
            CredentialError::DeadlineExceeded
        } else {
            CredentialError::Failed(timed_out(url, self.sub_timeout))
        }
    }
}

enum StepError {
    Retryable(String),
    Fatal(CredentialError),
}

/// Client for EC2's instance metadata service over `IMDSv2`.
#[derive(Debug)]
pub struct Imds {
    base: String,
}

impl Imds {
    fn new(base: String) -> Self {
        Self { base }
    }

    /// Client for this EC2 instance's link-local metadata endpoint.
    pub fn ec2() -> Self {
        Self::new(BASE.to_owned())
    }

    /// Client targeting a custom metadata root URL.
    pub fn at(base: impl Into<String>) -> Self {
        Self::new(base.into())
    }

    /// Private IPv4 address of the instance.
    pub fn local_ipv4(&self) -> Result<Ipv4Addr, String> {
        self.fetch(Item::LocalIpv4)
    }

    /// Public IPv4 address of the instance.
    pub fn public_ipv4(&self) -> Result<Ipv4Addr, String> {
        self.fetch(Item::PublicIpv4)
    }

    pub(crate) fn credentials(
        &self,
        caller_deadline: Deadline,
        attempt_deadline: Deadline,
        max_attempts: usize,
        sleeper: &Sleeper,
    ) -> Result<Credentials, CredentialError> {
        self.fetch_credentials(caller_deadline, attempt_deadline, max_attempts, sleeper)
    }

    #[doc(hidden)]
    pub fn credentials_with_sleeper(
        &self,
        deadline: Deadline,
        max_attempts: usize,
        sleeper: &Sleeper,
    ) -> Result<Credentials, CredentialError> {
        self.fetch_credentials(deadline, deadline, max_attempts, sleeper)
    }

    fn fetch(&self, item: Item) -> Result<Ipv4Addr, String> {
        let by = Deadline::after(IMDS_TIMEOUT);
        let deadlines = ImdsDeadline {
            caller: by,
            sub: by,
            sub_timeout: IMDS_TIMEOUT,
        };
        let agent = imds_agent(None);
        let token_url = format!("{}/api/token", self.base);
        let token = fetch_token_step(&agent, &self.base, deadlines)
            .map_err(|err| step_error_message(err, &token_url))?;
        let item_url = format!("{}/meta-data/{}", self.base, item.path());
        let body = fetch_text_step(&agent, &item_url, &token, MAX_BODY_BYTES, deadlines, None)
            .map_err(|err| step_error_message(err, &item_url))?;
        let address = body.trim();
        address.parse().map_err(|_| {
            format!(
                "the instance metadata's `{}` is `{}`, which is no IPv4 address: expected the \
                 instance's address, as EC2 assigns it",
                item.path(),
                address.escape_debug()
            )
        })
    }

    fn fetch_credentials(
        &self,
        caller_deadline: Deadline,
        attempt_deadline: Deadline,
        max_attempts: usize,
        sleeper: &Sleeper,
    ) -> Result<Credentials, CredentialError> {
        let deadlines = ImdsDeadline {
            caller: caller_deadline,
            sub: attempt_deadline.earlier(Deadline::after(IMDS_CREDENTIALS_TIMEOUT)),
            sub_timeout: IMDS_CREDENTIALS_TIMEOUT,
        };
        let agent = imds_agent(Some(IMDS_CONNECT_TIMEOUT));
        let attempts = max_attempts.max(1);
        for attempt in 1..=attempts {
            match self.credentials_attempt(&agent, deadlines) {
                Ok(creds) => return Ok(creds),
                Err(StepError::Fatal(error)) => return Err(error),
                Err(StepError::Retryable(message)) => {
                    if attempt == attempts {
                        return Err(CredentialError::Failed(message));
                    }
                    sleep_backoff(attempt, deadlines, sleeper, &self.base)?;
                }
            }
        }
        Err(CredentialError::Failed(
            "IMDS credential retrieval exhausted attempts".to_owned(),
        ))
    }

    fn credentials_attempt(
        &self,
        agent: &ureq::Agent,
        deadlines: ImdsDeadline,
    ) -> Result<Credentials, StepError> {
        let tok = fetch_token_step(agent, &self.base, deadlines)?;
        let role = fetch_role_step(agent, &self.base, &tok, deadlines)?;
        let encoded_role = encode_component(&role);
        let creds_url = format!(
            "{}/meta-data/iam/security-credentials/{encoded_role}",
            self.base
        );
        let body = fetch_text_step(
            agent,
            &creds_url,
            &tok,
            MAX_IMDS_CREDENTIAL_BYTES,
            deadlines,
            None,
        )?;
        parse_imds_credentials(&body).map_err(|msg| StepError::Fatal(CredentialError::Failed(msg)))
    }
}

fn imds_agent(timeout_connect: Option<Duration>) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        // Never route a link-local metadata request through a proxy from the environment.
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0);
    if let Some(connect) = timeout_connect {
        builder = builder.timeout_connect(Some(connect));
    }
    builder.build().into()
}

fn sleep_backoff(
    attempt: usize,
    deadlines: ImdsDeadline,
    sleeper: &Sleeper,
    url: &str,
) -> Result<(), CredentialError> {
    let Some(left) = deadlines.sub.remaining() else {
        return Err(deadlines.timeout_error(url));
    };
    let factor = u64::try_from(attempt).unwrap_or(u64::MAX);
    let delay = Duration::from_millis(50_u64.saturating_mul(factor));
    if delay >= left {
        let caller_expired = deadlines.caller.remaining().is_none_or(|c| delay >= c);
        return Err(if caller_expired {
            CredentialError::DeadlineExceeded
        } else {
            CredentialError::Failed(timed_out(url, deadlines.sub_timeout))
        });
    }
    sleeper.sleep(delay);
    deadlines
        .sub
        .remaining()
        .map(|_| ())
        .ok_or_else(|| deadlines.timeout_error(url))
}

fn fetch_token_step(
    agent: &ureq::Agent,
    base: &str,
    deadlines: ImdsDeadline,
) -> Result<Token, StepError> {
    let url = format!("{base}/api/token");
    let left = deadlines.remaining(&url)?;
    let response = agent
        .put(&url)
        .header(TOKEN_TTL_HEADER, TOKEN_TTL_SECONDS)
        .config()
        .timeout_global(Some(left))
        .build()
        .send("")
        .map_err(|error| classify_ureq_error(&url, error, deadlines))?;
    let status = response.status();
    if !status.is_success() {
        return Err(classify_status(&url, status, false));
    }
    let body = read_bounded_text(response, MAX_BODY_BYTES, &url, deadlines)?;
    Token::parse(&body).map_err(|msg| StepError::Fatal(CredentialError::Failed(msg)))
}

fn fetch_role_step(
    agent: &ureq::Agent,
    base: &str,
    token: &Token,
    deadlines: ImdsDeadline,
) -> Result<String, StepError> {
    let url = format!("{base}/meta-data/iam/security-credentials/");
    let body = fetch_text_step(
        agent,
        &url,
        token,
        MAX_BODY_BYTES,
        deadlines,
        Some("no IAM instance profile is attached to this EC2 instance (IMDS returned 404)"),
    )?;
    let role = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| {
            StepError::Fatal(CredentialError::Failed(
                "no IAM instance profile is attached to this EC2 instance (IMDS returned an \
                 empty role list)"
                    .to_owned(),
            ))
        })?;
    if !is_valid_iam_role_name(role) {
        return Err(StepError::Fatal(CredentialError::Failed(
            "IMDS returned an invalid IAM role name".to_owned(),
        )));
    }
    Ok(role.to_owned())
}

fn fetch_text_step(
    agent: &ureq::Agent,
    url: &str,
    token: &Token,
    limit: u64,
    deadlines: ImdsDeadline,
    not_found: Option<&str>,
) -> Result<String, StepError> {
    let left = deadlines.remaining(url)?;
    let response = agent
        .get(url)
        .header(TOKEN_HEADER, token.0.clone())
        .config()
        .timeout_global(Some(left))
        .build()
        .call()
        .map_err(|error| classify_ureq_error(url, error, deadlines))?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND
        && let Some(msg) = not_found
    {
        return Err(StepError::Fatal(CredentialError::Failed(msg.to_owned())));
    }
    if !status.is_success() {
        return Err(classify_status(url, status, true));
    }
    read_bounded_text(response, limit, url, deadlines)
}

fn read_bounded_text(
    mut response: ureq::http::Response<ureq::Body>,
    limit: u64,
    url: &str,
    deadlines: ImdsDeadline,
) -> Result<String, StepError> {
    // Work around `ureq`'s `LimitReader` exact-size off-by-one by reading `limit + 1` bytes.
    let body = response
        .body_mut()
        .with_config()
        .limit(limit + 1)
        .read_to_string()
        .map_err(|error| classify_ureq_error(url, error, deadlines))?;
    if body.len() as u64 > limit {
        return Err(StepError::Fatal(CredentialError::Failed(format!(
            "{url}: IMDS response exceeded {limit} bytes"
        ))));
    }
    Ok(body)
}

fn classify_ureq_error(url: &str, error: ureq::Error, deadlines: ImdsDeadline) -> StepError {
    match error {
        ureq::Error::Timeout(ureq::Timeout::Global) => {
            StepError::Fatal(deadlines.timeout_error(url))
        }
        ureq::Error::Timeout(_)
        | ureq::Error::Io(_)
        | ureq::Error::BodyStalled
        | ureq::Error::ConnectionFailed => {
            if deadlines.caller.remaining().is_none() {
                StepError::Fatal(CredentialError::DeadlineExceeded)
            } else {
                StepError::Retryable(failed(url, &error))
            }
        }
        other => StepError::Fatal(CredentialError::Failed(failed(url, &other))),
    }
}

fn step_error_message(error: StepError, url: &str) -> String {
    match error {
        StepError::Retryable(msg) | StepError::Fatal(CredentialError::Failed(msg)) => msg,
        StepError::Fatal(CredentialError::DeadlineExceeded) => timed_out(url, IMDS_TIMEOUT),
    }
}

fn classify_status(url: &str, status: StatusCode, retry_unauthorized: bool) -> StepError {
    let code = status.as_u16();
    if code == 403 || code == 404 {
        return StepError::Fatal(CredentialError::Failed(refused(url, status)));
    }
    if (retry_unauthorized && code == 401) || (500..=599).contains(&code) {
        return StepError::Retryable(refused(url, status));
    }
    StepError::Fatal(CredentialError::Failed(refused(url, status)))
}

/// Validates IAM `roleNameType` (`[A-Za-z0-9_+=,.@-]{1,64}`), rejecting `.` and `..`.
fn is_valid_iam_role_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_+=,.@-".contains(&b))
}

/// Parses IMDS credentials JSON without ever echoing secret values or raw serde text.
fn parse_imds_credentials(body: &str) -> Result<Credentials, String> {
    let value: Value = serde_json::from_str(body).map_err(|err| {
        format!(
            "IMDS credentials response is not valid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| "IMDS credentials response is not a JSON object".to_owned())?;
    let code = object.get("Code").and_then(Value::as_str);
    if code != Some("Success") {
        return Err("IMDS credentials response did not report Code \"Success\"".to_owned());
    }
    let access_key_id = required_string(object, "AccessKeyId")?;
    let secret_access_key = required_string(object, "SecretAccessKey")?;
    let session_token = required_string(object, "Token")?;
    let exp_raw = required_string(object, "Expiration")?;
    let expiration = Timestamp::from_str(&exp_raw).map_err(|_| {
        "IMDS credentials response has an invalid RFC 3339 Expiration field".to_owned()
    })?;
    let creds = Credentials {
        access_key_id,
        secret_access_key,
        session_token: Some(session_token),
        expiration: Some(expiration),
    };
    creds.validate()?;
    Ok(creds)
}

fn required_string(
    object: &serde_json::Map<String, Value>,
    key: &'static str,
) -> Result<String, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("IMDS credentials response is missing non-empty `{key}`"))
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

fn timed_out(url: &str, timeout: Duration) -> String {
    format!(
        "{url}: timed out after {timeout:?}: expected the instance metadata service to answer, as \
         on an EC2 instance"
    )
}
