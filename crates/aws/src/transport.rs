//! Synchronous `SigV4` HTTP transport over `ureq` with TLS roots, retries, jitter, and skew
//! calibration.

use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, thread};

use jiff::SignedDuration;
use jiff::fmt::rfc2822::DateTimeParser;
use ring::rand::{SecureRandom as _, SystemRandom};
use stdx::Deadline;
use ureq::http::{HeaderMap, HeaderValue};
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig};

use crate::Region;
use crate::credentials::{CredentialCache, CredentialError, Env, LeasedCredentials};
use crate::endpoint::{self, EndpointOverride};
use crate::error::{self, AwsError, ErrorKind, Operation};
use crate::query::encode_query_string;
use crate::sigv4::{SignInput, sign_request};

pub(crate) const CALL_TIMEOUT: Duration = Duration::from_mins(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: usize = 25;
pub(crate) const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: u64 = 64 * 1024;
const CLOCK_SKEW_THRESHOLD: SignedDuration = SignedDuration::from_mins(4);
const MAX_BACKOFF_MS: u64 = 20_000;

const SYSTEM_CA_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
];

const PROXY_ENV_VARS: &[&str] = &[
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

static RFC7231: DateTimeParser = DateTimeParser::new().relaxed_weekday(true);

/// Controls retry backoff sleeping so offline tests run with zero real sleeps.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub enum Sleeper {
    Real,
    Noop,
    Record(Arc<Mutex<Vec<Duration>>>),
}

impl Sleeper {
    pub(crate) fn sleep(&self, duration: Duration) {
        match self {
            Self::Real => thread::sleep(duration),
            Self::Noop => {}
            Self::Record(recorded) => stdx::unpoisoned(recorded.lock()).push(duration),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Method {
    Post,
    Delete,
}

impl Method {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }
}

pub(crate) struct HttpRequest<'a> {
    pub(crate) operation: Operation,
    pub(crate) method: Method,
    pub(crate) path: &'a str,
    pub(crate) query: &'a [(String, String)],
    pub(crate) headers: &'a [(String, String)],
    pub(crate) body: &'a [u8],
}

pub(crate) struct HttpResponse {
    pub(crate) body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct Transport {
    agent: ureq::Agent,
    region: Region,
    endpoint_override: Option<EndpointOverride>,
    credentials: CredentialCache,
    sleeper: Sleeper,
    random: SystemRandom,
}

pub(crate) struct TransportInit {
    pub(crate) roots: RootCerts,
    pub(crate) env: Env,
    pub(crate) region: Region,
    pub(crate) endpoint_override: Option<EndpointOverride>,
    pub(crate) credentials: CredentialCache,
    pub(crate) sleeper: Sleeper,
}

struct ServiceErrorContext<'a> {
    operation: Operation,
    headers: &'a HeaderMap,
    signing_time: jiff::Timestamp,
    generation: Option<u64>,
    attempt: usize,
    deadline: Deadline,
}

impl Transport {
    pub(crate) fn new(init: TransportInit) -> Self {
        let is_loopback = init
            .endpoint_override
            .as_ref()
            .is_some_and(EndpointOverride::is_loopback);
        let is_loopback_http = init
            .endpoint_override
            .as_ref()
            .is_some_and(EndpointOverride::is_http);
        let proxy = proxy_for(&init.env, is_loopback);
        let agent = ureq::Agent::config_builder()
            .tls_config(TlsConfig::builder().root_certs(init.roots).build())
            .https_only(!is_loopback_http)
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(proxy)
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build()
            .into();
        Self {
            agent,
            region: init.region,
            endpoint_override: init.endpoint_override,
            credentials: init.credentials,
            sleeper: init.sleeper,
            random: SystemRandom::new(),
        }
    }

    pub(crate) fn random_hex_token(&self, operation: Operation) -> Result<String, AwsError> {
        let mut bytes = [0_u8; 32];
        self.random
            .fill(&mut bytes)
            .map_err(|_| AwsError::invalid_request(operation, "system randomness unavailable"))?;
        let mut token = String::with_capacity(64);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(token, "{byte:02x}");
        }
        Ok(token)
    }

    pub(crate) fn send(
        &self,
        req: &HttpRequest<'_>,
        deadline: Deadline,
    ) -> Result<HttpResponse, AwsError> {
        let ep = endpoint::resolve(
            req.operation.service(),
            &self.region,
            self.endpoint_override.as_ref(),
        );
        let url = build_url(&ep.base_url, req.path, req.query);
        let mut state = RetryState::default();

        for attempt in 1..=MAX_ATTEMPTS {
            if let Some(body) = self.send_attempt(req, &ep, &url, attempt, deadline, &mut state)? {
                return Ok(HttpResponse { body });
            }
        }
        Err(AwsError {
            operation: req.operation,
            kind: ErrorKind::Transport("AWS request exhausted retry attempts".to_owned()),
        })
    }

    fn send_attempt(
        &self,
        req: &HttpRequest<'_>,
        ep: &endpoint::Endpoint,
        url: &str,
        attempt: usize,
        deadline: Deadline,
        state: &mut RetryState,
    ) -> Result<Option<Vec<u8>>, AwsError> {
        if deadline.remaining().is_none() {
            return Err(deadline_exceeded(req.operation));
        }
        let leased = match state.forced_lease.take() {
            Some(leased) => leased,
            None => self
                .credentials
                .lease(deadline)
                .map_err(|err| map_credential_error(req.operation, err))?,
        };
        let Some(remaining) = deadline.remaining() else {
            return Err(deadline_exceeded(req.operation));
        };
        let signing_time = self.signing_time();
        let signed = sign_request(&SignInput {
            method: req.method.as_str(),
            host: &ep.host,
            path: req.path,
            query: req.query,
            headers: req.headers,
            body: req.body,
            credentials: &leased.credentials,
            service: req.operation.service().signing_name(),
            signing_region: &ep.signing_region,
            now: signing_time,
        });
        match self.execute_once(req, url, &signed, remaining.min(ATTEMPT_TIMEOUT)) {
            Ok(AttemptOutcome::Success(body)) => {
                self.credentials.note_response_observed();
                Ok(Some(body))
            }
            Ok(AttemptOutcome::Error {
                status,
                headers,
                body,
            }) => {
                let aws_err = error::parse_error_response(req.operation, status, &headers, &body);
                let ctx = ServiceErrorContext {
                    operation: req.operation,
                    headers: &headers,
                    signing_time,
                    generation: leased.generation,
                    attempt,
                    deadline,
                };
                match self.handle_service_error(aws_err, &ctx, state) {
                    RetryDecision::Retry => Ok(None),
                    RetryDecision::Stop(err) => Err(err),
                }
            }
            Err(ureq_err) => {
                match self.handle_transport_error(req.operation, ureq_err, attempt, deadline, state)
                {
                    RetryDecision::Retry => Ok(None),
                    RetryDecision::Stop(err) => Err(err),
                }
            }
        }
    }

    fn signing_time(&self) -> jiff::Timestamp {
        self.credentials.effective_now()
    }

    fn execute_once(
        &self,
        req: &HttpRequest<'_>,
        url: &str,
        signed: &crate::sigv4::SignedRequest,
        timeout: Duration,
    ) -> Result<AttemptOutcome, ureq::Error> {
        let mut auth = HeaderValue::from_str(&signed.authorization)
            .map_err(|err| ureq::Error::Http(err.into()))?;
        auth.set_sensitive(true);
        let token_header = match &signed.session_token {
            Some(token) => {
                let mut val =
                    HeaderValue::from_str(token).map_err(|err| ureq::Error::Http(err.into()))?;
                val.set_sensitive(true);
                Some(val)
            }
            None => None,
        };
        let response = match req.method {
            Method::Post => prepare_request(
                self.agent.post(url),
                req.headers,
                signed,
                auth,
                token_header,
                timeout,
            )
            .send(req.body)?,
            Method::Delete => prepare_request(
                self.agent.delete(url),
                req.headers,
                signed,
                auth,
                token_header,
                timeout,
            )
            .call()?,
        };
        read_attempt_response(response)
    }

    fn handle_service_error(
        &self,
        aws_err: AwsError,
        ctx: &ServiceErrorContext<'_>,
        state: &mut RetryState,
    ) -> RetryDecision {
        if !state.skew_retried
            && ctx.attempt < MAX_ATTEMPTS
            && aws_err.is_clock_skew_candidate()
            && self.try_calibrate_clock_skew(ctx.headers, ctx.signing_time)
        {
            state.skew_retried = true;
            return RetryDecision::Retry;
        }
        if !state.cred_retried
            && ctx.attempt < MAX_ATTEMPTS
            && aws_err.is_expired_token_candidate()
            && let Some(failed_gen) = ctx.generation
        {
            self.credentials.note_response_observed();
            state.cred_retried = true;
            return match self.credentials.force_refresh(failed_gen, ctx.deadline) {
                Ok(refreshed) => {
                    state.forced_lease = Some(refreshed);
                    RetryDecision::Retry
                }
                Err(err) => RetryDecision::Stop(map_credential_error(ctx.operation, err)),
            };
        }
        if ctx.attempt < MAX_ATTEMPTS && aws_err.is_retryable() {
            let server_delay = parse_retry_after(ctx.headers);
            let delay =
                self.backoff_delay(state.backoff_attempt, aws_err.is_throttling(), server_delay);
            state.backoff_attempt += 1;
            if self.sleep_within(delay, ctx.deadline) {
                return RetryDecision::Retry;
            }
        }
        if !aws_err.is_retryable() {
            self.credentials.note_response_observed();
        }
        RetryDecision::Stop(aws_err)
    }

    fn handle_transport_error(
        &self,
        operation: Operation,
        ureq_err: ureq::Error,
        attempt: usize,
        deadline: Deadline,
        state: &mut RetryState,
    ) -> RetryDecision {
        if let ureq::Error::BodyExceedsLimit(_) = ureq_err {
            return RetryDecision::Stop(AwsError::decode(
                operation,
                format!("response body exceeded {MAX_RESPONSE_BYTES} bytes"),
            ));
        }
        if deadline.remaining().is_none() {
            return RetryDecision::Stop(AwsError {
                operation,
                kind: ErrorKind::DeadlineExceeded,
            });
        }
        if attempt < MAX_ATTEMPTS && is_retryable_ureq_error(&ureq_err) {
            let delay = self.backoff_delay(state.backoff_attempt, false, None);
            state.backoff_attempt += 1;
            if self.sleep_within(delay, deadline) {
                return RetryDecision::Retry;
            }
        }
        let kind = match ureq_err {
            ureq::Error::Timeout(_) if deadline.remaining().is_none() => {
                ErrorKind::DeadlineExceeded
            }
            other => ErrorKind::Transport(other.to_string()),
        };
        RetryDecision::Stop(AwsError { operation, kind })
    }

    fn try_calibrate_clock_skew(&self, headers: &HeaderMap, signing_time: jiff::Timestamp) -> bool {
        let Some(date_str) = headers.get("date").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Ok(server_time) = RFC7231.parse_timestamp(date_str) else {
            return false;
        };
        self.credentials
            .calibrate_clock_skew(server_time, signing_time, CLOCK_SKEW_THRESHOLD)
    }

    fn backoff_delay(
        &self,
        backoff_attempt: usize,
        throttled: bool,
        server_delay: Option<Duration>,
    ) -> Duration {
        let base_ms: u64 = if throttled { 1_000 } else { 500 };
        let shift = u32::try_from(backoff_attempt).unwrap_or(10).min(10);
        let ceiling_ms = base_ms.saturating_mul(1_u64 << shift).min(MAX_BACKOFF_MS);
        let mut bytes = [0_u8; 8];
        let jitter_ms = if self.random.fill(&mut bytes).is_ok() {
            u64::from_le_bytes(bytes) % ceiling_ms.saturating_add(1)
        } else {
            ceiling_ms
        };
        let jittered = Duration::from_millis(jitter_ms);
        let cap = Duration::from_millis(MAX_BACKOFF_MS);
        match server_delay {
            Some(server) => jittered.max(server).min(cap),
            None => jittered,
        }
    }

    fn sleep_within(&self, delay: Duration, deadline: Deadline) -> bool {
        let Some(left) = deadline.remaining() else {
            return false;
        };
        if delay >= left {
            return false;
        }
        self.sleeper.sleep(delay);
        deadline.remaining().is_some()
    }
}

#[derive(Default)]
struct RetryState {
    skew_retried: bool,
    cred_retried: bool,
    backoff_attempt: usize,
    forced_lease: Option<LeasedCredentials>,
}

enum AttemptOutcome {
    Success(Vec<u8>),
    Error {
        status: u16,
        headers: HeaderMap,
        body: Vec<u8>,
    },
}

enum RetryDecision {
    Retry,
    Stop(AwsError),
}

fn prepare_request<B>(
    mut builder: ureq::RequestBuilder<B>,
    headers: &[(String, String)],
    signed: &crate::sigv4::SignedRequest,
    auth: HeaderValue,
    token: Option<HeaderValue>,
    timeout: Duration,
) -> ureq::RequestBuilder<B> {
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder = builder
        .header("X-Amz-Date", &signed.amz_date)
        .header("Authorization", auth);
    if let Some(tok) = token {
        builder = builder.header("X-Amz-Security-Token", tok);
    }
    builder.config().timeout_global(Some(timeout)).build()
}

fn read_attempt_response(
    response: ureq::http::Response<ureq::Body>,
) -> Result<AttemptOutcome, ureq::Error> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    if (200..300).contains(&status) {
        // Read `MAX_RESPONSE_BYTES + 1` to avoid `ureq`'s exact-size `LimitReader` off-by-one.
        let body = response
            .into_body()
            .with_config()
            .limit(MAX_RESPONSE_BYTES + 1)
            .read_to_vec()?;
        if body.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(ureq::Error::BodyExceedsLimit(MAX_RESPONSE_BYTES));
        }
        return Ok(AttemptOutcome::Success(body));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_ERROR_BYTES)
        .read_to_end(&mut body)
        .map_err(ureq::Error::from)?;
    Ok(AttemptOutcome::Error {
        status,
        headers,
        body,
    })
}

fn build_url(base_url: &str, path: &str, query: &[(String, String)]) -> String {
    if query.is_empty() {
        format!("{base_url}{path}")
    } else {
        format!("{base_url}{path}?{}", encode_query_string(query))
    }
}

fn is_retryable_ureq_error(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Timeout(_)
            | ureq::Error::Io(_)
            | ureq::Error::BodyStalled
            | ureq::Error::ConnectionFailed
            | ureq::Error::HostNotFound
    )
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(raw) = headers.get("retry-after").and_then(|v| v.to_str().ok())
        && let Ok(secs) = raw.trim().parse::<u64>()
    {
        return Some(Duration::from_secs(secs.min(MAX_BACKOFF_MS / 1_000)));
    }
    if let Some(raw) = headers
        .get("x-amz-retry-after")
        .and_then(|v| v.to_str().ok())
        && let Ok(millis) = raw.trim().parse::<u64>()
    {
        return Some(Duration::from_millis(millis.min(MAX_BACKOFF_MS)));
    }
    None
}

fn map_credential_error(operation: Operation, error: CredentialError) -> AwsError {
    match error {
        CredentialError::DeadlineExceeded => AwsError {
            operation,
            kind: ErrorKind::DeadlineExceeded,
        },
        CredentialError::Failed(message) => AwsError {
            operation,
            kind: ErrorKind::Credentials(message),
        },
    }
}

fn proxy_for(env: &Env, is_loopback: bool) -> Option<ureq::Proxy> {
    if is_loopback {
        return None;
    }
    match env {
        Env::Process => ureq::Proxy::try_from_env(),
        Env::Map(_) => PROXY_ENV_VARS
            .iter()
            .filter_map(|name| env.get_non_empty(name))
            .find_map(|raw| ureq::Proxy::new(&raw).ok()),
    }
}

pub(crate) fn system_roots(env: &Env) -> Result<RootCerts, String> {
    for var in ["AWS_CA_BUNDLE", "SSL_CERT_FILE"] {
        if let Some(explicit) = env.get_non_empty_os(var) {
            let path = PathBuf::from(&*explicit);
            let bytes = fs::read(&path)
                .map_err(|error| format!("{var} ({}) cannot be read: {error}", path.display()))?;
            let certs = parse_pem_bundle(&bytes);
            if certs.is_empty() {
                return Err(format!(
                    "{var} ({}) contains no PEM certificates",
                    path.display()
                ));
            }
            return Ok(RootCerts::from(certs));
        }
    }
    for path in SYSTEM_CA_BUNDLES {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let certs = parse_pem_bundle(&bytes);
        if !certs.is_empty() {
            return Ok(RootCerts::from(certs));
        }
    }
    Ok(RootCerts::WebPki)
}

fn deadline_exceeded(operation: Operation) -> AwsError {
    AwsError {
        operation,
        kind: ErrorKind::DeadlineExceeded,
    }
}

fn parse_pem_bundle(bytes: &[u8]) -> Vec<Certificate<'static>> {
    ureq::tls::parse_pem(bytes)
        .filter_map(Result::ok)
        .filter_map(|item| match item {
            PemItem::Certificate(cert) => Some(cert),
            _ => None,
        })
        .collect()
}
