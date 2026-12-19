mod envelope;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;

use config::controller::Name;
use config::{ClientPartKind, ClientParts};
pub use envelope::{
    CONTAINERD, Drain, DrainReason, EC2, Envelope, Envelopes, Taken, Version, deployment, drained,
    take,
};
use serde::Deserialize;
use voice::say;

use crate::{ReleasePin, Source};

#[derive(Deserialize)]
pub struct Deployment {
    pub name: Name,
    pub members: Source,
    pub modal_pull_role: Option<aws::RoleArn>,
    pub release: Option<ReleasePin>,
}

pub fn tables(value: &str, named: &str) -> Result<toml::Table, String> {
    toml::from_str(value)
        .map_err(|error| format!("{named} aren't TOML: {}", error.to_string().trim_end()))
}

#[expect(
    clippy::too_many_arguments,
    reason = "a job's configuration is made of each, which its two callers give apart"
)]
pub fn configuration(
    mut tables: toml::Table,
    named: &str,
    envelope: Envelope,
    private: Option<Ipv4Addr>,
    parts: &ClientParts,
    credentials: &BTreeMap<ClientPartKind, PathBuf>,
    public_ipv4: &Result<Ipv4Addr, String>,
    upstreams: toml::Value,
) -> Result<String, String> {
    for key in ["gateway", "upstreams"] {
        if tables.contains_key(key) {
            return Err(format!(
                "{named} hold `[{key}]`, which each job sets: remove it from them"
            ));
        }
    }
    if let Some(private) = private {
        let gateway =
            toml::Table::from_iter([("private".to_owned(), format!("{private}:0").into())]);
        tables.insert("gateway".to_owned(), gateway.into());
    }
    parts.complete(&mut tables, credentials, public_ipv4, named)?;
    tables.insert("upstreams".to_owned(), upstreams);
    remove_unknown(&mut tables, named, envelope)?;
    toml::to_string(&tables).map_err(|error| written(&error))
}

pub fn written(error: &toml::ser::Error) -> String {
    format!("writing the job's configuration: {error}")
}

fn remove_unknown(tables: &mut toml::Table, named: &str, envelope: Envelope) -> Result<(), String> {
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
