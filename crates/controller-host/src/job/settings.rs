mod envelope;

use config::controller::Name;
pub(crate) use envelope::{CONTAINERD, Drain, EC2, Envelope, Envelopes, Taken, drained, take};
use serde::Deserialize;
use voice::say;

use super::Source;
use crate::host::ReleasePin;

#[derive(Deserialize)]
pub(crate) struct Deployment {
    pub(crate) name: Name,
    pub(crate) members: Source,
    pub(crate) modal_pull_role: Option<aws::RoleArn>,
    pub(crate) release: Option<ReleasePin>,
}

pub(crate) fn tables(value: &str, named: &str) -> Result<toml::Table, String> {
    toml::from_str(value)
        .map_err(|error| format!("{named} aren't TOML: {}", error.to_string().trim_end()))
}

pub(crate) fn deployment(
    settings: &mut toml::Table,
    named: &str,
    envelopes: Envelopes,
) -> Result<(Envelope, Deployment), String> {
    let envelope = envelope::envelope(settings, named, envelopes)?;
    let Some(deployment) = settings.remove(envelope::DEPLOYMENT) else {
        return Err(envelope::no_deployment(named, envelopes));
    };
    let deployment = deployment.try_into().map_err(|error: toml::de::Error| {
        let error = error.to_string();
        format!(
            "{named} hold a `[deployment]` that is refused: {}: {}",
            error.trim_end(),
            envelopes.update
        )
    })?;
    Ok((envelope, deployment))
}

pub(super) fn remove_unknown(
    tables: &mut toml::Table,
    named: &str,
    envelope: Envelope,
) -> Result<(), String> {
    let unknown =
        config::remove_unknown(tables).map_err(|error| format!("{named} are refused: {error}"))?;
    if unknown.is_empty() {
        return Ok(());
    }
    let keys = unknown.join(", ");
    let (version, newest) = match envelope {
        Envelope::Known(version) => {
            return Err(format!(
                "{named} hold {keys}, which no table of envelope {version}'s settings takes: \
                 correct or remove each"
            ));
        }
        Envelope::Later { version, newest } => (version, newest),
    };
    // Once, as Cargo warns of each key of a manifest that it doesn't know:
    // https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/src/workspace/parser/mod.rs#L3003-L3015
    say(format_args!(
        "{named} are of envelope {version}, a later minor than this release knows, {newest}, and \
         hold {keys}, which it ignores: to take them, raise `.pumpkinversion` to a release that \
         knows {version}"
    ));
    Ok(())
}
