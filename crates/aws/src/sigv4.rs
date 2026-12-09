//! Pure AWS Signature Version 4 (`AWS4-HMAC-SHA256`) request signer.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use jiff::Timestamp;
use ring::digest::{SHA256, digest};
use ring::hmac::{HMAC_SHA256, Key, sign};

use crate::credentials::Credentials;
use crate::query::{encode_component, encode_path};

/// Inputs for signing one HTTP request with `SigV4`.
pub struct SignInput<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    pub query: &'a [(String, String)],
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub credentials: &'a Credentials,
    pub service: &'a str,
    pub signing_region: &'a str,
    pub now: Timestamp,
}

/// Output of signing a request, including intermediate canonical strings for vector tests.
#[derive(PartialEq, Eq)]
pub struct SignedRequest {
    pub canonical_request: String,
    pub string_to_sign: String,
    pub authorization: String,
    pub amz_date: String,
    pub signed_headers: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for SignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let canonical_request = if self.session_token.is_some() {
            redact_canonical_security_token(&self.canonical_request)
        } else {
            self.canonical_request.clone()
        };
        f.debug_struct("SignedRequest")
            .field("canonical_request", &canonical_request)
            .field("string_to_sign", &self.string_to_sign)
            .field("authorization", &self.authorization)
            .field("amz_date", &self.amz_date)
            .field("signed_headers", &self.signed_headers)
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

fn redact_canonical_security_token(canonical_request: &str) -> String {
    let mut out = String::with_capacity(canonical_request.len());
    for line in canonical_request.split_inclusive('\n') {
        if line.starts_with("x-amz-security-token:") {
            out.push_str("x-amz-security-token:<redacted>");
            if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Computes the `SigV4` canonical request, string-to-sign, and `Authorization` header.
pub fn sign_request(input: &SignInput<'_>) -> SignedRequest {
    let amz_date = input.now.strftime("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = &amz_date[..8];

    let canonical_uri = canonical_uri(input.path);
    let canonical_query = canonical_query_string(input.query);
    let (canonical_headers, signed_headers) = canonical_headers(
        input.host,
        &amz_date,
        input.credentials.session_token.as_deref(),
        input.headers,
    );
    let payload_hash = sha256_hex(input.body);

    let canonical_request = format!(
        "{}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        input.method.to_ascii_uppercase(),
    );
    let scope = format!(
        "{date_stamp}/{}/{}/aws4_request",
        input.signing_region, input.service
    );
    let canonical_hash = sha256_hex(canonical_request.as_bytes());
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{canonical_hash}");

    let signature = derive_signature(
        &input.credentials.secret_access_key,
        date_stamp,
        input.signing_region,
        input.service,
        &string_to_sign,
    );
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, \
         Signature={signature}",
        input.credentials.access_key_id
    );

    SignedRequest {
        canonical_request,
        string_to_sign,
        authorization,
        amz_date,
        signed_headers,
        session_token: input.credentials.session_token.clone(),
    }
}

/// Resolves dot segments and consecutive slashes per RFC 3986 §5.2.4 and `botocore/utils.py`.
pub fn normalize_url_path(path: &str) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    let mut output: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            output.pop();
        } else {
            output.push(segment);
        }
    }
    let first = if path.starts_with('/') { "/" } else { "" };
    if first.is_empty() && output.is_empty() {
        return "/".to_owned();
    }
    let trailing_slash = path == "."
        || path == ".."
        || path.ends_with('/')
        || path.ends_with("/.")
        || path.ends_with("/..");
    let last = if trailing_slash && !output.is_empty() {
        "/"
    } else {
        ""
    };
    format!("{first}{}{last}", output.join("/"))
}

fn canonical_uri(path: &str) -> String {
    encode_path(&normalize_url_path(path))
}

fn canonical_query_string(query: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (encode_component(k), encode_component(v)))
        .collect();
    encoded.sort();
    let mut out = String::new();
    for (index, (k, v)) in encoded.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

fn canonical_headers(
    host: &str,
    amz_date: &str,
    session_token: Option<&str>,
    extra: &[(String, String)],
) -> (String, String) {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in extra {
        let lower = name.to_ascii_lowercase();
        // Signer-owned headers are authoritative and never merged with caller duplicates.
        if matches!(
            lower.as_str(),
            "host" | "x-amz-date" | "x-amz-security-token" | "authorization"
        ) {
            continue;
        }
        map.entry(lower).or_default().push(trimall(value));
    }
    map.insert("host".to_owned(), vec![trimall(host)]);
    map.insert("x-amz-date".to_owned(), vec![trimall(amz_date)]);
    if let Some(token) = session_token {
        map.insert("x-amz-security-token".to_owned(), vec![trimall(token)]);
    }

    let mut canonical = String::new();
    let mut signed = String::new();
    for (index, (name, values)) in map.iter().enumerate() {
        if index > 0 {
            signed.push(';');
        }
        signed.push_str(name);
        canonical.push_str(name);
        canonical.push(':');
        canonical.push_str(&values.join(","));
        canonical.push('\n');
    }
    (canonical, signed)
}

/// Trims outer ASCII whitespace and collapses internal runs of whitespace to one ASCII space.
fn trimall(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_space = false;
    for ch in value
        .trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n'))
        .chars()
    {
        if matches!(ch, ' ' | '\t' | '\r' | '\n') {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out
}

fn derive_signature(
    secret: &str,
    date_stamp: &str,
    signing_region: &str,
    service: &str,
    string_to_sign: &str,
) -> String {
    let secret_key = format!("AWS4{secret}");
    let k_date = hmac_sha256(secret_key.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(k_date.as_ref(), signing_region.as_bytes());
    let k_service = hmac_sha256(k_region.as_ref(), service.as_bytes());
    let k_signing = hmac_sha256(k_service.as_ref(), b"aws4_request");
    let signature = hmac_sha256(k_signing.as_ref(), string_to_sign.as_bytes());
    hex_lower(signature.as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> ring::hmac::Tag {
    let key = Key::new(HMAC_SHA256, key);
    sign(&key, data)
}

fn sha256_hex(data: &[u8]) -> String {
    hex_lower(digest(&SHA256, data).as_ref())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
