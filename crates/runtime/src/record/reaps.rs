//! A provider chooses its own sandbox IDs. A removal receipt identifies
//! the run, provider and sandbox whose deletion the reap confirmed.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ownership::Deletion;
use provider::{SandboxId, Undeleted};
use schema::ir::{Name, Sha256Digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stdx::Context as _;

use crate::log;

pub(crate) const REAPS: &str = "reaps.jsonl";

#[derive(Deserialize, Serialize)]
#[serde(tag = "reaped", rename_all = "snake_case", deny_unknown_fields)]
enum Receipt {
    Removed {
        provider: Name,
        id: String,
        at_ns: String,
        checksum: Sha256Digest,
    },
}

fn digest(run: &str, provider: &Name, id: &str, at_ns: &str) -> Result<Sha256Digest, String> {
    let bytes =
        serde_json::to_vec(&(run, provider, id, at_ns)).context("encoding the sandbox removal")?;
    Ok(Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes))))
}

pub(crate) fn append(
    run: &str,
    mut bytes: Vec<u8>,
    at: Duration,
    provider: &Name,
    ids: &[SandboxId],
    deleted: &Result<(), Undeleted>,
    replace: impl FnOnce(&[u8]) -> Result<(), String>,
) -> Result<Vec<SandboxId>, String> {
    let mut confirmed = Vec::new();
    let at_ns = log::nanos(at);
    for id in ids {
        if deleted
            .as_ref()
            .is_err_and(|failed| failed.why(id).is_some())
        {
            continue;
        }
        let line = Receipt::Removed {
            provider: provider.clone(),
            id: id.as_str().to_owned(),
            at_ns: at_ns.clone(),
            checksum: digest(run, provider, id.as_str(), &at_ns)?,
        };
        serde_json::to_writer(&mut bytes, &line).context("encoding the sandbox removal")?;
        bytes.push(b'\n');
        confirmed.push(id.clone());
    }
    if !confirmed.is_empty() {
        replace(&bytes)?;
    }
    Ok(confirmed)
}

pub(super) fn apply<'a>(
    run: &str,
    receipts: impl Iterator<Item = &'a mut ownership::Receipt>,
    bytes: &[u8],
) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let removed = removed(run, bytes).context(REAPS)?;
    for receipt in receipts {
        if let ownership::Receipt::Created {
            provider,
            id,
            delete,
        } = receipt
            && removed.get(provider).is_some_and(|ids| ids.contains(id))
        {
            *delete = Some(Deletion::Deleted);
        }
    }
    Ok(())
}

fn removed(run: &str, bytes: &[u8]) -> Result<BTreeMap<Name, BTreeSet<String>>, String> {
    let mut removed = BTreeMap::<Name, BTreeSet<String>>::new();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let line = line
            .strip_suffix(b"\n")
            .ok_or("incomplete removal receipt")?;
        let Receipt::Removed {
            provider,
            id,
            at_ns,
            checksum,
        } = serde_json::from_slice(line).map_err(|error| error.to_string())?;
        if checksum != digest(run, &provider, &id, &at_ns)? {
            return Err("invalid removal receipt checksum".into());
        }
        removed.entry(provider).or_default().insert(id);
    }
    Ok(removed)
}
