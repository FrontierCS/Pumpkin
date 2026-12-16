//! A provider can reuse an ID. A deletion covers only the slots that
//! had a durable assignment when the sweep submitted that ID.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ownership::Deletion;
use provider::SandboxId;
use schema::ir::{Name, Sha256Digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stdx::Context as _;

use crate::log;
use crate::sandbox::sweep::Deletions;

pub(crate) const REAPS: &str = "reaps.jsonl";

#[derive(Deserialize, Serialize)]
#[serde(tag = "reaped", rename_all = "snake_case", deny_unknown_fields)]
enum Receipt {
    Removed {
        provider: Name,
        id: String,
        at_ns: String,
        slots: Option<Vec<String>>,
        checksum: Sha256Digest,
    },
}

fn digest(
    run: &str,
    provider: &Name,
    id: &str,
    at_ns: &str,
    slots: Option<&[String]>,
) -> Result<Sha256Digest, String> {
    let bytes = match slots {
        Some(slots) => serde_json::to_vec(&(run, provider, id, at_ns, slots)),
        None => serde_json::to_vec(&(run, provider, id, at_ns)),
    }
    .context("encoding the sandbox removal")?;
    Ok(Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes))))
}

pub(crate) fn append(
    run: &str,
    mut bytes: Vec<u8>,
    at: Duration,
    provider: &Name,
    batch: &Deletions,
    replace: impl FnOnce(&[u8]) -> Result<(), String>,
) -> Result<Vec<SandboxId>, String> {
    let mut confirmed = Vec::new();
    let at_ns = log::nanos(at);
    for id in &batch.ids {
        if batch
            .deleted
            .as_ref()
            .is_err_and(|failed| failed.why(id).is_some())
        {
            continue;
        }
        let slots = batch.slots(id);
        let line = Receipt::Removed {
            provider: provider.clone(),
            id: id.as_str().to_owned(),
            at_ns: at_ns.clone(),
            slots: Some(slots.to_vec()),
            checksum: digest(run, provider, id.as_str(), &at_ns, Some(slots))?,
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

pub(super) fn apply(
    run: &str,
    claims: &mut BTreeMap<String, ownership::Receipt>,
    bytes: &[u8],
) -> Result<BTreeMap<Name, BTreeSet<String>>, String> {
    let mut legacy = BTreeMap::<Name, BTreeSet<String>>::new();
    let receipts = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .map(|line| read(run, line))
        .collect::<Result<Vec<_>, _>>()
        .context(REAPS)?;
    for Receipt::Removed {
        provider,
        id,
        slots,
        ..
    } in receipts
    {
        // Older receipts prove a deletion but cannot identify its allocation.
        let Some(slots) = slots else {
            legacy.entry(provider).or_default().insert(id);
            continue;
        };
        for slot in slots {
            if let Some(ownership::Receipt::Created {
                provider: on,
                id: assigned,
                delete,
            }) = claims.get_mut(&slot)
                && *on == provider
                && *assigned == id
            {
                *delete = Some(Deletion::Deleted);
            }
        }
    }
    Ok(legacy)
}

fn read(run: &str, line: &[u8]) -> Result<Receipt, String> {
    let line = line
        .strip_suffix(b"\n")
        .ok_or("incomplete removal receipt")?;
    let receipt = serde_json::from_slice(line).map_err(|error| error.to_string())?;
    let Receipt::Removed {
        provider,
        id,
        at_ns,
        slots,
        checksum,
    } = &receipt;
    if *checksum != digest(run, provider, id, at_ns, slots.as_deref())? {
        return Err("invalid removal receipt checksum".into());
    }
    Ok(receipt)
}
