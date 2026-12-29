mod envelope;
mod pin;

use std::collections::BTreeMap;
use std::path::PathBuf;

use config::{ClientPartKind, ClientParts, Upstreams};
pub use envelope::{Drain, OLDEST, drained};
use envelope::{Envelope, NAMED, NEWEST};
pub use pin::ReleasePin;
use stdx::Context as _;
use voice::say;

pub struct Settings {
    envelope: Envelope,
    pub drain: Option<Drain>,
    pub release: Option<ReleasePin>,
    tables: toml::Table,
}

pub fn read(text: &str) -> Result<Settings, String> {
    let mut tables: toml::Table = toml::from_str(text)
        .map_err(|error| format!("{NAMED} aren't TOML: {}", error.to_string().trim_end()))?;
    let envelope = envelope::take(&mut tables)?;
    let mut taken = |key: &str| tables.remove(key);
    let drain = taken("drain").map(toml::Value::try_into).transpose();
    let release = taken("release").map(toml::Value::try_into).transpose();
    Ok(Settings {
        envelope,
        drain: drain.context(format_args!("{NAMED} hold a wrong `drain`"))?,
        release: release.context(format_args!("{NAMED} hold a wrong `release`"))?,
        tables,
    })
}

pub struct Sent {
    pub parts: ClientParts,
    pub credentials: BTreeMap<ClientPartKind, PathBuf>,
    pub upstreams: Upstreams,
}

pub fn configuration(settings: Settings, sent: Sent) -> Result<String, String> {
    let Settings {
        envelope,
        mut tables,
        ..
    } = settings;
    let Sent {
        parts,
        credentials,
        upstreams,
    } = sent;
    if tables.contains_key("upstreams") {
        return Err(format!(
            "{NAMED} hold `[upstreams]`, which each job sets: remove it from them"
        ));
    }
    let upstreams = toml::Value::try_from(upstreams).map_err(|error| written(&error))?;
    parts.complete(&mut tables, &credentials, NAMED)?;
    tables.insert("upstreams".to_owned(), upstreams);
    remove_unknown(&mut tables, envelope)?;
    toml::to_string(&tables).map_err(|error| written(&error))
}

fn written(error: &toml::ser::Error) -> String {
    format!("writing the job's configuration: {error}")
}

fn remove_unknown(tables: &mut toml::Table, envelope: Envelope) -> Result<(), String> {
    let unknown =
        config::remove_unknown(tables).map_err(|error| format!("{NAMED} are refused: {error}"))?;
    if unknown.is_empty() {
        return Ok(());
    }
    let keys = unknown.join(", ");
    let version = match envelope {
        Envelope::Known(version) => {
            return Err(format!(
                "{NAMED} hold {keys}, which no table of envelope {version}'s settings takes: \
                 correct or remove each"
            ));
        }
        Envelope::Later(version) => version,
    };
    // As Cargo warns of a manifest's unknown keys:
    // https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/src/workspace/parser/mod.rs#L3003-L3015
    say(format_args!(
        "{NAMED} are of envelope {version}, a later minor than this release knows, {NEWEST}, and \
         hold {keys}, which it ignores: for them to count, take the launcher and `.pumpkinversion` \
         of a release that knows {version}"
    ));
    Ok(())
}

#[cfg(test)]
mod tests;
