//! RFC 3986 percent-encoding and form encoding for AWS Query and EC2 Query requests.

use std::fmt::Write as _;

/// Percent-encodes `input` per RFC 3986, leaving unreserved bytes unencoded.
pub(crate) fn encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    encode_component_into(input, &mut out);
    out
}

fn encode_component_into(input: &str, out: &mut String) {
    for byte in input.bytes() {
        if is_unreserved(byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
}

/// Percent-encodes a normalized URI path, preserving `/` separators.
pub(crate) fn encode_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if is_unreserved(byte) || byte == b'/' {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Encodes `(key, value)` pairs as an RFC 3986 query string joined by `&`.
pub(crate) fn encode_query_string(pairs: &[(String, String)]) -> String {
    encode_pairs(pairs)
}

fn encode_pairs(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        encode_component_into(key, &mut out);
        out.push('=');
        encode_component_into(value, &mut out);
    }
    out
}

const fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
}

/// Ordered form parameters for AWS Query and EC2 Query POST bodies.
pub(crate) struct FormParams {
    pairs: Vec<(String, String)>,
}

impl FormParams {
    pub(crate) fn new(action: &str, version: &str) -> Self {
        Self {
            pairs: vec![
                ("Action".to_owned(), action.to_owned()),
                ("Version".to_owned(), version.to_owned()),
            ],
        }
    }

    pub(crate) fn push(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.push_pair(key.into(), value.into());
    }

    pub(crate) fn push_opt(&mut self, key: impl Into<String>, value: Option<impl Into<String>>) {
        if let Some(value) = value {
            self.push_pair(key.into(), value.into());
        }
    }

    /// Serializes a 1-indexed EC2 Query list (`Name.1`, `Name.2`, ...).
    pub(crate) fn push_ec2_list(&mut self, name: &str, values: &[&str]) {
        for (index, value) in values.iter().enumerate() {
            self.push_pair(format!("{name}.{}", index + 1), (*value).to_owned());
        }
    }

    /// Serializes a 1-indexed AWS Query list (`Name.member.1`, `Name.member.2`, ...).
    pub(crate) fn push_query_list(&mut self, name: &str, values: &[&str]) {
        for (index, value) in values.iter().enumerate() {
            self.push_pair(format!("{name}.member.{}", index + 1), (*value).to_owned());
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        encode_pairs(&self.pairs).into_bytes()
    }

    fn push_pair(&mut self, key: String, value: String) {
        self.pairs.push((key, value));
    }
}
