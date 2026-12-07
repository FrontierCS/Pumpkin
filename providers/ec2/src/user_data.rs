//! The user data of a sandbox's instance: the [`Start`], which `ec2-boot` and `extract-boot.py`
//! read, and a cloud-config with no shell interpolation, which holds no secret. Its files are two
//! systemd units and the static boot extractor; its commands start the boot unit.

use std::time::Duration;

use ec2_boot::{ATTESTATION_DIR, CONSOLE_PREFIX, Start};
use serde_json::{Value, json};

const BOOT: &str = include_str!("pumpkin-ec2-boot.service");
const BOOT_UNIT: &str = "pumpkin-ec2-boot.service";

const BOOTS_ONCE: &str = include_str!("pumpkin-boots-once.service");
const BOOTS_ONCE_UNIT: &str = "pumpkin-boots-once.service";

const EXTRACT_BOOT: &str = include_str!("extract-boot.py");
const EXTRACT_BOOT_PATH: &str = "/run/pumpkin/extract-boot.py";

// How long the boot's commands get to end once their unit is stopped, as by a deadline poweroff,
// before they are killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The user data that boots `start`'s sandbox.
pub(crate) fn user_data(start: &Start) -> Result<String, String> {
    // Whole microseconds, as logind takes the time, of whole seconds, so the deadline is the
    // start's to the second.
    let pulls_by_micros = u128::from(start.pulls_by_unix_seconds) * 1_000_000;
    let filled = [
        ("@PREFIX@", CONSOLE_PREFIX),
        ("@PULLS_BY_MICROS@", &pulls_by_micros.to_string()),
        ("@STOP_SECONDS@", &STOP_TIMEOUT.as_secs().to_string()),
        ("@BOOTS_ONCE@", BOOTS_ONCE_UNIT),
    ];
    let boot = (filled.iter()).fold(BOOT.to_owned(), |unit, (placeholder, value)| {
        unit.replace(placeholder, value)
    });
    let boots_once = BOOTS_ONCE.replace("@ATTESTATION_DIR@", ATTESTATION_DIR);
    let config = json!({
        "write_files": [
            // Kept for a later boot, which it ends.
            file(&format!("/etc/systemd/system/{BOOTS_ONCE_UNIT}"), &boots_once, None),
            // In memory, so a later boot has none.
            file(&format!("/run/systemd/system/{BOOT_UNIT}"), &boot, None),
            file(EXTRACT_BOOT_PATH, EXTRACT_BOOT, Some("0700")),
        ],
        // cloud-init quotes each word of a list, so no shell reads one:
        // https://github.com/canonical/cloud-init/blob/905d10891051496bd196798b2a8e0d77f161db74/cloudinit/util.py#L2180-L2203
        "runcmd": [
            ["systemctl", "daemon-reload"],
            ["systemctl", "start", "--no-block", BOOT_UNIT],
        ],
    });
    // JSON, which YAML reads as it is.
    let config = format!("#cloud-config\n{config:#}\n");
    ec2_boot::user_data(&config, start)
}

fn file(path: &str, content: &str, permissions: Option<&str>) -> Value {
    let mut file = json!({ "path": path, "content": content });
    if let Some(permissions) = permissions {
        file["permissions"] = permissions.into();
    }
    file
}
