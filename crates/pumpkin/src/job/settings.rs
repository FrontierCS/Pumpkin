//! What a job takes of a controller's settings across the envelopes that make them. The settings
//! name the version of the envelope that made them, as `envelope = "M.m"`. Their `[deployment]` is
//! the host's ([`deployment`]), and a job leaves it out unread. They may hold keys that this build
//! doesn't know. They may hold `drain = {}` (or `drain = { reason = "..." }`), which refuses each
//! job that starts while it is set.
//!
//! A minor adds only keys that a release of an older minor may safely ignore. A key that every
//! release must honour needs a major. So does any removal or change of what a release relies on. A
//! release takes settings of its own major alone, of `OLDEST`'s minor or a later one. In settings
//! of `NEWEST`'s minor or an older one, a job refuses a key that it doesn't know, as a typo. In
//! settings of a later minor, it ignores such a key and names it in its log.

mod envelope;

pub(crate) use envelope::{Drain, NEWEST, OLDEST, Taken, Version, drained, take};
use serde::Deserialize;
use voice::say;

use super::Source;
use crate::config;
use crate::config::controller::Name;
use crate::host::ReleasePin;

/// The `[deployment]` of a controller's settings, which the deployment wrote.
#[derive(Deserialize)]
pub(crate) struct Deployment {
    /// The `name` that the deployment was applied with.
    pub(crate) name: Name,
    /// The list of the members' keys: an SSM parameter, or a file of the host's.
    pub(crate) members: Source,
    /// The IAM role Modal assumes to pull images from ECR, when deployed on AWS with Modal.
    pub(crate) modal_pull_role: Option<aws::RoleArn>,
    /// The pinned Pumpkin release that an EC2 controller syncs in place.
    pub(crate) release: Option<ReleasePin>,
}

/// Parses `value`, the text of a controller's settings named as `named`, as TOML's tables.
pub(crate) fn tables(value: &str, named: &str) -> Result<toml::Table, String> {
    toml::from_str(value)
        .map_err(|error| format!("{named} aren't TOML: {}", error.to_string().trim_end()))
}

/// Removes the version of the envelope and the `[deployment]` from `settings`, a controller's
/// settings named as `named`, and returns both. Fails unless the version is in the form `M.m`, and
/// this build takes it. Fails too if the settings hold no `[deployment]`, or one that lacks a key.
// A key that a later minor adds to the table is ignored, as a job ignores such keys of the
// settings.
pub(crate) fn deployment(
    settings: &mut toml::Table,
    named: &str,
) -> Result<(Version, Deployment), String> {
    let version = envelope::envelope(settings, named)?;
    let Some(deployment) = settings.remove(envelope::DEPLOYMENT) else {
        return Err(envelope::no_deployment(named));
    };
    let deployment = deployment.try_into().map_err(|error: toml::de::Error| {
        let error = error.to_string();
        format!(
            "{named} hold a `[deployment]` that is refused: {}: write its `name` and `members` \
             as deploy/aws or deploy/containerd's README does",
            error.trim_end()
        )
    })?;
    Ok((version, deployment))
}

/// Removes from `tables` the keys that no table of a configuration takes, and names them in the
/// job's log. `tables` is a job's configuration made of `named`, of envelope `version`. Settings of
/// a later minor than `NEWEST` may hold such keys. Fails if settings of `NEWEST` or an older minor
/// hold any. Fails too if `tables` isn't a configuration once they are gone.
pub(super) fn remove_unknown(
    tables: &mut toml::Table,
    named: &str,
    version: Version,
) -> Result<(), String> {
    let unknown =
        config::remove_unknown(tables).map_err(|error| format!("{named} are refused: {error}"))?;
    if unknown.is_empty() {
        return Ok(());
    }
    let keys = unknown.join(", ");
    if !version.later(NEWEST) {
        return Err(format!(
            "{named} hold {keys}, which no table of envelope {version}'s settings takes: correct \
             or remove each"
        ));
    }
    // Once, as Cargo warns of each key of a manifest that it doesn't know:
    // https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/src/workspace/parser/mod.rs#L3003-L3015
    say(format_args!(
        "{named} are of envelope {version}, a later minor than this release knows, {NEWEST}, and \
         hold {keys}, which it ignores: to take them, raise `.pumpkinversion` to a release that \
         knows {version}"
    ));
    Ok(())
}
