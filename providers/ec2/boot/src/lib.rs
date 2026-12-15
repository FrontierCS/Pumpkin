//! Shared types and MIME multipart user-data codec between the EC2 provider and `ec2-boot`.
//!
//! [`Start`] rides in an unhandled MIME part rather than cloud-config because cloud-init logs
//! merged cloud-config whole, whereas unhandled parts log only the first 24 characters of line 1.

use std::net::SocketAddrV4;

pub mod asset;

use schema::ir::User;
use schema::workflow::Resources;
use serde::{Deserialize, Serialize};

pub const CONTAINERD_NAMESPACE: &str = "pumpkin";

pub const SANDBOXD_IN_IMAGE: &str = "/sandboxd";

pub const BOOT_IN_IMAGE: &str = "/ec2-boot";

/// Root-only runtime directory for `resolv.conf`, `hosts`, and `sandbox.log`.
pub const ATTESTATION_DIR: &str = "/run/pumpkin";

/// Cloud-init's root-only copy of the instance's user data.
pub const USER_DATA_FILE: &str = "/var/lib/cloud/instance/user-data.txt";

/// Prefix for `ec2-boot` lines written to the serial console.
pub const CONSOLE_PREFIX: &str = "pumpkin-ec2:";

const BOUNDARY: &str = "pumpkin-ec2-part";

// Unhandled MIME type so cloud-init leaves the part untouched for `ec2-boot`.
const START_TYPE: &str = "application/x-pumpkin-ec2-start";

// Sentinel first line so cloud-init's 24-char unhandled-part log never prints payload values.
const START_LINE: &str = "pumpkin-ec2 start";

/// Parameters `ec2-boot start` reads from user data to launch the sandbox container.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    /// Hard-end Unix timestamp (seconds); powers off the instance once the container is running.
    pub hard_end_unix_seconds: u64,
    /// Create-deadline Unix timestamp (seconds); bounds image pulls and boot commands before start.
    pub pulls_by_unix_seconds: u64,
    pub role_image: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<asset::Mount>,
    pub sandboxd_image: String,
    pub user: User,
    pub resources: Resources,
    /// Optional `docker-credential-<helper>` suffix for registry pulls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_helper: Option<String>,
    pub gateway: SocketAddrV4,
    pub ops: bool,
    pub model: bool,
}

/// AWS-signed instance identity document and RSA-SHA256 signature sent as sandbox attestation.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub document: String,
    pub signature: String,
}

/// Encodes `cloud_config` and `start` as a MIME multipart message for cloud-init.
pub fn user_data(cloud_config: &str, start: &Start) -> Result<String, String> {
    let Ok(start) = serde_json::to_string(start) else {
        unreachable!(
            "a start can't be written as JSON, though it holds only strings, numbers, booleans \
             and an address"
        )
    };
    let delimiter = format!("--{BOUNDARY}");
    if cloud_config.contains(&delimiter) {
        return Err(format!(
            "the user data's cloud-config holds `{delimiter}`, the parts' boundary: expected none"
        ));
    }
    // A workflow's mount path can contain the delimiter. Escape it inside the JSON string.
    let start = start.replace(&delimiter, &format!(r"\u002d-{BOUNDARY}"));
    Ok(format!(
        "{}{cloud_config}\n{}{start}\n--{BOUNDARY}--\n",
        header(),
        start_part()
    ))
}

/// Extracts [`Start`] from a multipart message written by [`user_data`].
pub fn start_in(user_data: &str) -> Result<Start, String> {
    let Some(parts) = user_data.strip_prefix(&header()) else {
        return Err(format!(
            "it doesn't begin with the header that names the boundary `{BOUNDARY}`: expected \
             the user data of a Pumpkin sandbox"
        ));
    };
    let Some((_, start)) = parts.split_once(&start_part()) else {
        return Err(format!(
            "it holds no part of type `{START_TYPE}` that begins `{START_LINE}`: expected the \
             user data of a Pumpkin sandbox"
        ));
    };
    let Some((start, _)) = start.split_once(&format!("\n--{BOUNDARY}")) else {
        return Err("its start's part has no end: expected the boundary after it".to_owned());
    };
    serde_json::from_str(start).map_err(|error| {
        format!(
            "its start can't be read, at line {} of the start, column {}: expected a start's \
             JSON, as the provider writes it",
            error.line(),
            error.column()
        )
    })
}

/// Extracts `ec2-boot` console lines starting at [`CONSOLE_PREFIX`].
pub fn boot_lines(console: &str) -> impl Iterator<Item = &str> {
    (console.lines()).filter_map(|line| line.find(CONSOLE_PREFIX).map(|at| &line[at..]))
}

fn header() -> String {
    format!(
        "Content-Type: multipart/mixed; boundary=\"{BOUNDARY}\"\n\
         MIME-Version: 1.0\n\
         \n\
         --{BOUNDARY}\n\
         Content-Type: text/cloud-config\n\
         \n"
    )
}

fn start_part() -> String {
    format!("--{BOUNDARY}\nContent-Type: {START_TYPE}\n\n{START_LINE}\n")
}
