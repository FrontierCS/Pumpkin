//! Typed AWS API operations, errors, wire error envelope parsing, and retry classification.

use std::fmt;

use serde_json::Value;
use ureq::http::HeaderMap;

use crate::endpoint::Service;
use crate::xml;

/// One of the 12 AWS API operations executed by Pumpkin's native client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    StsGetCallerIdentity,
    Ec2RunInstances,
    Ec2DescribeInstances,
    Ec2TerminateInstances,
    Ec2StartInstances,
    Ec2GetConsoleOutput,
    Ec2DescribeLaunchTemplateVersions,
    SchedulerCreateSchedule,
    SchedulerDeleteSchedule,
    SsmGetParameter,
    IamGetInstanceProfile,
    IamSimulatePrincipalPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Xml,
    RestJson,
    Json11,
}

impl Operation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::StsGetCallerIdentity => "sts:GetCallerIdentity",
            Self::Ec2RunInstances => "ec2:RunInstances",
            Self::Ec2DescribeInstances => "ec2:DescribeInstances",
            Self::Ec2TerminateInstances => "ec2:TerminateInstances",
            Self::Ec2StartInstances => "ec2:StartInstances",
            Self::Ec2GetConsoleOutput => "ec2:GetConsoleOutput",
            Self::Ec2DescribeLaunchTemplateVersions => "ec2:DescribeLaunchTemplateVersions",
            Self::SchedulerCreateSchedule => "scheduler:CreateSchedule",
            Self::SchedulerDeleteSchedule => "scheduler:DeleteSchedule",
            Self::SsmGetParameter => "ssm:GetParameter",
            Self::IamGetInstanceProfile => "iam:GetInstanceProfile",
            Self::IamSimulatePrincipalPolicy => "iam:SimulatePrincipalPolicy",
        }
    }

    pub(crate) const fn service(self) -> Service {
        match self {
            Self::StsGetCallerIdentity => Service::Sts,
            Self::Ec2RunInstances
            | Self::Ec2DescribeInstances
            | Self::Ec2TerminateInstances
            | Self::Ec2StartInstances
            | Self::Ec2GetConsoleOutput
            | Self::Ec2DescribeLaunchTemplateVersions => Service::Ec2,
            Self::SchedulerCreateSchedule | Self::SchedulerDeleteSchedule => Service::Scheduler,
            Self::SsmGetParameter => Service::Ssm,
            Self::IamGetInstanceProfile | Self::IamSimulatePrincipalPolicy => Service::Iam,
        }
    }

    pub(crate) const fn protocol(self) -> Protocol {
        match self {
            Self::StsGetCallerIdentity
            | Self::Ec2RunInstances
            | Self::Ec2DescribeInstances
            | Self::Ec2TerminateInstances
            | Self::Ec2StartInstances
            | Self::Ec2GetConsoleOutput
            | Self::Ec2DescribeLaunchTemplateVersions
            | Self::IamGetInstanceProfile
            | Self::IamSimulatePrincipalPolicy => Protocol::Xml,
            Self::SchedulerCreateSchedule | Self::SchedulerDeleteSchedule => Protocol::RestJson,
            Self::SsmGetParameter => Protocol::Json11,
        }
    }
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Failure from one AWS API call, carrying the operation and structured error kind.
#[derive(Debug)]
pub struct AwsError {
    pub operation: Operation,
    pub kind: ErrorKind,
}

/// Categorized cause of an [`AwsError`].
#[derive(Debug)]
pub enum ErrorKind {
    Service {
        status: u16,
        code: String,
        message: String,
        request_id: Option<String>,
    },
    Http {
        status: u16,
        body_snippet: String,
        request_id: Option<String>,
    },
    Transport(String),
    Credentials(String),
    InvalidRequest(String),
    Decode(String),
    DeadlineExceeded,
}

const THROTTLING_CODES: &[&str] = &[
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestLimitExceeded",
    "RequestThrottled",
    "RequestThrottledException",
    "TooManyRequestsException",
    "LimitExceededException",
    "EC2ThrottledException",
    "SlowDown",
    "PriorRequestNotComplete",
    "ProvisionedThroughputExceededException",
];

const TRANSIENT_CODES: &[&str] = &[
    "RequestTimeout",
    "RequestTimeoutException",
    "InternalFailure",
    "InternalError",
    "ServiceUnavailable",
    "ServiceFailure",
    "ServiceFailureException",
    "InternalServerException",
    "InternalServerError",
];

const CLOCK_SKEW_CODES: &[&str] = &[
    "RequestTimeTooSkewed",
    "RequestExpired",
    "InvalidSignatureException",
    "AuthFailure",
    "SignatureDoesNotMatch",
    "RequestInTheFuture",
];

const REQUEST_WIDE_AUTH_CODES: &[&str] = &[
    "InvalidClientTokenId",
    "SignatureDoesNotMatch",
    "InvalidSignatureException",
    "UnrecognizedClientException",
    "MissingAuthenticationToken",
    "ExpiredToken",
    "ExpiredTokenException",
    "RequestExpired",
    "RequestTimeTooSkewed",
    "RequestInTheFuture",
    "AuthFailure",
];

impl AwsError {
    pub fn code(&self) -> Option<&str> {
        self.service_code()
    }

    pub fn is_code(&self, code: &str) -> bool {
        self.service_code() == Some(code)
    }

    fn service_code(&self) -> Option<&str> {
        match &self.kind {
            ErrorKind::Service { code, .. } => Some(code.as_str()),
            ErrorKind::Http { .. }
            | ErrorKind::Transport(_)
            | ErrorKind::Credentials(_)
            | ErrorKind::InvalidRequest(_)
            | ErrorKind::Decode(_)
            | ErrorKind::DeadlineExceeded => None,
        }
    }

    /// True only for non-retryable, non-request-wide-auth 4xx service errors that can be isolated
    /// per resource in a batch fallback (such as `UnauthorizedOperation` or `InvalidInstanceID`).
    pub fn is_isolatable_client_error(&self) -> bool {
        let ErrorKind::Service { status, code, .. } = &self.kind else {
            return false;
        };
        if !(400..500).contains(status) || *status == 429 {
            return false;
        }
        let code = code.as_str();
        !THROTTLING_CODES.contains(&code)
            && !TRANSIENT_CODES.contains(&code)
            && !REQUEST_WIDE_AUTH_CODES.contains(&code)
    }

    pub(crate) fn is_throttling(&self) -> bool {
        match &self.kind {
            ErrorKind::Service { status, code, .. } => {
                *status == 429 || THROTTLING_CODES.contains(&code.as_str())
            }
            ErrorKind::Http { status, .. } => *status == 429,
            ErrorKind::Transport(_)
            | ErrorKind::Credentials(_)
            | ErrorKind::InvalidRequest(_)
            | ErrorKind::Decode(_)
            | ErrorKind::DeadlineExceeded => false,
        }
    }

    pub(crate) fn is_retryable(&self) -> bool {
        match &self.kind {
            ErrorKind::Service { status, code, .. } => {
                matches!(status, 429 | 500 | 502 | 503 | 504)
                    || THROTTLING_CODES.contains(&code.as_str())
                    || TRANSIENT_CODES.contains(&code.as_str())
            }
            ErrorKind::Http { status, .. } => matches!(status, 429 | 500 | 502 | 503 | 504),
            ErrorKind::Transport(_)
            | ErrorKind::Credentials(_)
            | ErrorKind::InvalidRequest(_)
            | ErrorKind::Decode(_)
            | ErrorKind::DeadlineExceeded => false,
        }
    }

    pub(crate) fn is_clock_skew_candidate(&self) -> bool {
        self.service_code()
            .is_some_and(|code| CLOCK_SKEW_CODES.contains(&code))
    }

    pub(crate) fn is_expired_token_candidate(&self) -> bool {
        let Some(code) = self.service_code() else {
            return false;
        };
        matches!(
            code,
            "ExpiredToken" | "ExpiredTokenException" | "RequestExpired"
        ) || (self.operation.service() == Service::Ec2 && code == "AuthFailure")
    }

    pub(crate) fn invalid_request(operation: Operation, message: impl Into<String>) -> Self {
        Self {
            operation,
            kind: ErrorKind::InvalidRequest(message.into()),
        }
    }

    pub(crate) fn decode(operation: Operation, message: impl Into<String>) -> Self {
        Self {
            operation,
            kind: ErrorKind::Decode(message.into()),
        }
    }
}

impl std::error::Error for AwsError {}

impl fmt::Display for AwsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ErrorKind::Service {
                status,
                code,
                message,
                request_id,
            } => {
                write!(f, "{} failed (HTTP {status} {code})", self.operation)?;
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                if let Some(id) = request_id {
                    write!(f, " [request id: {id}]")?;
                }
                Ok(())
            }
            ErrorKind::Http {
                status,
                body_snippet,
                request_id,
            } => {
                write!(f, "{} failed with HTTP {status}", self.operation)?;
                if !body_snippet.is_empty() {
                    write!(f, ": {body_snippet}")?;
                }
                if let Some(id) = request_id {
                    write!(f, " [request id: {id}]")?;
                }
                Ok(())
            }
            ErrorKind::Transport(error) => write!(f, "{} transport error: {error}", self.operation),
            ErrorKind::Credentials(error) => {
                write!(f, "{} credentials error: {error}", self.operation)
            }
            ErrorKind::InvalidRequest(error) => {
                write!(f, "{} invalid request: {error}", self.operation)
            }
            ErrorKind::Decode(error) => {
                write!(f, "{} invalid response: {error}", self.operation)
            }
            ErrorKind::DeadlineExceeded => write!(f, "{} timed out", self.operation),
        }
    }
}

/// Parses a non-2xx AWS response across XML, REST-JSON, and JSON 1.1 error envelopes.
pub(crate) fn parse_error_response(
    operation: Operation,
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
) -> AwsError {
    let header_req_id = header_request_id(headers);
    let parsed = match operation.protocol() {
        Protocol::Xml => parse_xml_error(body, header_req_id.clone()),
        Protocol::RestJson => parse_rest_json_error(headers, body, header_req_id.clone()),
        Protocol::Json11 => parse_json11_error(headers, body, header_req_id.clone()),
    };
    let kind = match parsed {
        Some((code, message, request_id)) => ErrorKind::Service {
            status,
            code,
            message,
            request_id,
        },
        None => ErrorKind::Http {
            status,
            body_snippet: truncate_snippet(body),
            request_id: header_req_id,
        },
    };
    AwsError { operation, kind }
}

fn parse_xml_error(
    body: &[u8],
    header_req_id: Option<String>,
) -> Option<(String, String, Option<String>)> {
    let text = std::str::from_utf8(body).ok()?;
    let root = xml::parse(text).ok()?;
    let error = match root.name.as_str() {
        "Response" => root.child("Errors")?.child("Error")?,
        "ErrorResponse" => root.child("Error")?,
        _ => return None,
    };
    let code = error.non_empty_text_of("Code")?.trim().to_owned();
    let message = error.text_of("Message").unwrap_or("").trim().to_owned();
    let request_id = root
        .non_empty_text_of("RequestID")
        .or_else(|| root.non_empty_text_of("RequestId"))
        .map(|s| s.trim().to_owned())
        .or(header_req_id);
    Some((code, message, request_id))
}

fn parse_rest_json_error(
    headers: &HeaderMap,
    body: &[u8],
    request_id: Option<String>,
) -> Option<(String, String, Option<String>)> {
    let header_code = header_str(headers, "x-amzn-errortype").and_then(normalize_error_code);
    let json = serde_json::from_slice::<Value>(body).ok();
    let code = header_code.or_else(|| json.as_ref().and_then(json_error_code))?;
    let message = json
        .as_ref()
        .and_then(json_error_message)
        .unwrap_or_default();
    Some((code, message, request_id))
}

fn parse_json11_error(
    headers: &HeaderMap,
    body: &[u8],
    request_id: Option<String>,
) -> Option<(String, String, Option<String>)> {
    let json = serde_json::from_slice::<Value>(body).ok();
    let code = json
        .as_ref()
        .and_then(|v| v.get("__type").and_then(Value::as_str))
        .and_then(normalize_error_code)
        .or_else(|| header_str(headers, "x-amzn-errortype").and_then(normalize_error_code))
        .or_else(|| json.as_ref().and_then(json_error_code))?;
    let message = json
        .as_ref()
        .and_then(json_error_message)
        .unwrap_or_default();
    Some((code, message, request_id))
}

fn json_error_code(value: &Value) -> Option<String> {
    ["code", "Code", "__type"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .and_then(normalize_error_code)
}

fn json_error_message(value: &Value) -> Option<String> {
    ["message", "Message"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .map(|s| s.trim().to_owned())
}

/// Strips `:` suffix before `#` prefix and rejects empty or whitespace-only error codes.
fn normalize_error_code(raw: &str) -> Option<String> {
    let before_colon = raw.split(':').next().unwrap_or("");
    let after_hash = before_colon.rsplit('#').next().unwrap_or("");
    let trimmed = after_hash.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn header_request_id(headers: &HeaderMap) -> Option<String> {
    header_str(headers, "x-amzn-requestid")
        .or_else(|| header_str(headers, "x-amz-request-id"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn truncate_snippet(body: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(body);
    let end = lossy.floor_char_boundary(512.min(lossy.len()));
    lossy[..end].trim().to_owned()
}
