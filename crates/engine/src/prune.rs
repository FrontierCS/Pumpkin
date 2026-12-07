//! Eviction of unheld local containerd images when disk usage exceeds [`HIGH_PERCENT`].

use std::collections::{BTreeMap, BTreeSet};

use schema::ir::Image;
use serde::{Deserialize, Serialize};

/// Disk usage percent above which pruning evicts images.
// Leaves ~200 GiB on a 1 TiB volume so large task builds still fit.
pub const HIGH_PERCENT: u64 = 80;

pub(crate) const LOW_PERCENT: u64 = 60;

const _: () = assert!(LOW_PERCENT < HIGH_PERCENT && HIGH_PERCENT <= 100);

/// Disk capacity and space available to unprivileged users.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Disk {
    pub size_bytes: u64,
    pub free_bytes: u64,
}

impl Disk {
    /// Whether disk usage exceeds [`HIGH_PERCENT`].
    pub fn full(self) -> bool {
        self.used_bytes() > self.size_bytes / 100 * HIGH_PERCENT
    }

    /// Free bytes remaining when `LOW_PERCENT` of the disk is used.
    pub fn low_free_bytes(self) -> u64 {
        self.size_bytes - self.size_bytes / 100 * LOW_PERCENT
    }

    /// Used percent rounded up, counting root-reserved blocks as used (reads above `df`).
    pub fn used_percent(self) -> u64 {
        let used = u128::from(self.used_bytes()) * 100;
        let total = u128::from(self.size_bytes.max(1));
        u64::try_from(used.div_ceil(total)).unwrap_or(100).min(100)
    }

    fn used_bytes(self) -> u64 {
        self.size_bytes.saturating_sub(self.free_bytes)
    }
}

/// A local containerd image grouped by manifest digest.
#[derive(Debug, PartialEq, Eq)]
pub struct Cached {
    pub image: Image,
    pub tags: Vec<String>,
    pub size_bytes: u64,
}

/// Image digests and tags protected from pruning by live runs and builds.
#[derive(Debug, Default)]
pub struct Held {
    pub images: BTreeSet<Image>,
    pub tags: BTreeSet<String>,
}

impl Held {
    fn holds(&self, cached: &Cached) -> bool {
        self.images.contains(&cached.image) || cached.tags.iter().any(|tag| self.tags.contains(tag))
    }
}

/// Selects unheld images to evict (never-used first, then oldest `last_used`, tie-breaking by
/// digest) until estimated freed bytes reach `LOW_PERCENT`.
///
/// Each returned [`Cached`] carries only the tag names seen before eviction so callers do not
/// delete a held tag exported concurrently for the same digest.
pub fn evicted<U: Ord>(
    disk: Disk,
    cached: Vec<Cached>,
    last_used: impl Fn(&Image) -> Option<U>,
    held: &Held,
) -> Vec<Cached> {
    if !disk.full() {
        return Vec::new();
    }
    // Shared layers are counted per image; later prunes free any remainder.
    let excess_bytes = disk.low_free_bytes().saturating_sub(disk.free_bytes);
    let mut candidates: Vec<Cached> = (cached.into_iter())
        .filter(|cached| !held.holds(cached))
        .collect();
    candidates.sort_by_cached_key(|cached| (last_used(&cached.image), cached.image.clone()));
    let mut freed_bytes = 0u64;
    let mut evicted = Vec::new();
    for entry in candidates {
        if freed_bytes >= excess_bytes {
            break;
        }
        freed_bytes = freed_bytes.saturating_add(entry.size_bytes);
        evicted.push(entry);
    }
    evicted
}

/// Lists containerd single-platform images grouped by manifest digest with their total blob sizes.
pub fn containerd_images(client: &containerd::Client) -> Result<Vec<Cached>, String> {
    let mut by_digest: BTreeMap<Image, Vec<String>> = BTreeMap::new();
    for listed in client.list_images()? {
        if !containerd::MANIFEST_MEDIA_TYPES.contains(&listed.media_type.as_str()) {
            continue;
        }
        let Ok(digest) = Image::try_from(listed.digest) else {
            continue;
        };
        by_digest.entry(digest).or_default().push(listed.name);
    }
    let mut cached = Vec::with_capacity(by_digest.len());
    for (image, tags) in by_digest {
        let Some(first) = tags.first() else {
            continue;
        };
        let Some(info) = client.get_image(first)? else {
            continue;
        };
        cached.push(Cached {
            image,
            tags,
            size_bytes: info.size_bytes,
        });
    }
    Ok(cached)
}

/// Deletes the exact tag names in `evicted` so concurrently added held tags survive.
pub fn remove_containerd_images(
    client: &containerd::Client,
    evicted: &[Cached],
) -> Result<(), String> {
    for entry in evicted {
        for tag in &entry.tags {
            client.delete_image(tag)?;
        }
    }
    Ok(())
}
