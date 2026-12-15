//! The assets that a run's roles declare, published on their providers before any role starts.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::time::Duration;

use placement::{Placed, Placement};
use provider::{AssetDigest, AssetRef, Assets, HeldAsset, Publication, PublishedAsset};
use schema::ir::{Asset, AssetFiles, Name, Sha256Digest};
use schema::workflow::RoleId;
use sha2::{Digest as _, Sha256};

use crate::log::AssetPublished;
use crate::{Signal, Stopped, interruption};

pub(crate) type Held = BTreeMap<RoleId, Vec<HeldAsset>>;

pub(super) fn publishers<'p>(
    placed: &Placed,
    assets: impl Fn(RoleId) -> Option<&'p dyn Assets>,
) -> impl Iterator<Item = Result<(RoleId, &'p dyn Assets), String>> {
    let roles = placed.workflow().roles();
    roles
        .filter(|(_, sandbox)| !sandbox.assets.is_empty())
        .map(move |(role, _)| {
            let Some(service) = assets(role) else {
                let Placement {
                    provider: on,
                    class,
                    ..
                } = placed.placement(role);
                return Err(format!(
                    "provider `{on}`'s class `{class}` holds assets, and the provider publishes \
                     none: expected only a provider that publishes assets to offer a class that \
                     holds them"
                ));
            };
            Ok((role, service))
        })
}

pub(crate) fn publish<'p>(
    placed: &Placed,
    assets: impl Fn(RoleId) -> Option<&'p dyn Assets>,
    mut fill: impl FnMut(crate::record::claim::Launch, &dyn provider::Fill) -> Result<AssetRef, Stopped>,
    now: impl Fn() -> Duration,
    signal: impl Fn() -> Option<Signal>,
) -> Result<(Held, Vec<AssetPublished>), Stopped> {
    let workflow = placed.workflow();
    let mut published = BTreeMap::<(&Name, AssetDigest), AssetRef>::new();
    let (mut held, mut logged) = (BTreeMap::new(), Vec::new());
    for publisher in publishers(placed, assets) {
        let (role, assets) = publisher?;
        let sandbox = workflow.sandbox(role);
        let on = &placed.placement(role).provider;
        let mut held_by_role = Vec::new();
        for Asset { path, files } in &sandbox.assets {
            let reference = match published.entry((on, digest(files))) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(entry) => {
                    let digest = &entry.key().1;
                    let began = now();
                    let context = format!(
                        "publishing role `{}`'s asset at `{path}`, {digest}, on provider `{on}` failed",
                        sandbox.name
                    );
                    let publication = interruption::publish_with(
                        &signal,
                        |interrupted| assets.publish_asset(digest, files, interrupted),
                        format_args!("{context}"),
                    )?;
                    let PublishedAsset { reference, fetched } = match publication {
                        Publication::Ready(asset) => asset,
                        Publication::Fill(job) => {
                            let index = logged.len();
                            let launch = crate::record::claim::Launch {
                                provider: on.clone(),
                                name: Name::try_from(format!("fill-{index}"))?,
                                slot: format!("fills/{index}"),
                            };
                            let reference = fill(launch, &*job).map_err(|why| match why {
                                Stopped::Failed(why) => {
                                    Stopped::Failed(format!("{context}: {why}"))
                                }
                                interrupted @ Stopped::Interrupted(_) => interrupted,
                            })?;
                            interruption::publish_with(
                                &signal,
                                |_| Ok(job.cache(&reference)?),
                                format_args!("{context}"),
                            )?;
                            PublishedAsset {
                                reference,
                                fetched: true,
                            }
                        }
                    };
                    logged.push(AssetPublished {
                        provider: on.clone(),
                        digest: digest.clone(),
                        fetched,
                        took: now().saturating_sub(began),
                    });
                    entry.insert(reference).clone()
                }
            };
            let path = path.clone();
            held_by_role.push(HeldAsset { path, reference });
        }
        held.insert(role, held_by_role);
    }
    Ok((held, logged))
}

/// The digest of `files`, as [`AssetFiles`] defines it.
fn digest(files: &AssetFiles) -> AssetDigest {
    let mut files: Vec<_> = files.as_slice().iter().collect();
    // Bytewise, as `str` orders.
    files.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
    let mut lines = Sha256::new();
    for file in files {
        lines.update(format!("{}  {}\n", file.sha256.hex(), file.path));
    }
    AssetDigest::from(Sha256Digest::from(<[u8; 32]>::from(lines.finalize())))
}
