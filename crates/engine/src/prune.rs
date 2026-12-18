//! Eviction of unheld local containerd images when disk usage exceeds [`HIGH_PERCENT`].

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU64, NonZeroUsize};

use schema::ir::Image;
use serde::{Deserialize, Serialize};

/// Disk usage percent above which pruning evicts images.
// Leaves ~200 GiB on a 1 TiB volume so large task builds still fit.
pub const HIGH_PERCENT: u64 = 80;

pub(crate) const LOW_PERCENT: u64 = 60;

const _: () = assert!(
    LOW_PERCENT < HIGH_PERCENT && HIGH_PERCENT <= 100,
    "pruning starts above the high mark and stops at the low one, both percents of the disk"
);

/// Metadata for a single named image in a local image store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredImage {
    pub digest: String,
    pub size_bytes: u64,
}

/// One tag entry returned by [`ImageStore::list_images`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedImage {
    pub name: String,
    pub digest: String,
    pub media_type: String,
}

/// Local containerd-compatible image store used by builds and pruning.
pub trait ImageStore {
    fn get_image(&self, name: &str) -> Result<Option<StoredImage>, String>;

    fn list_images(&self) -> Result<Vec<ListedImage>, String>;

    fn delete_image(&self, name: &str) -> Result<(), String>;
}

impl ImageStore for containerd::Client {
    fn get_image(&self, name: &str) -> Result<Option<StoredImage>, String> {
        Ok(self.get_image(name)?.map(|info| StoredImage {
            digest: info.digest,
            size_bytes: info.size_bytes,
        }))
    }

    fn list_images(&self) -> Result<Vec<ListedImage>, String> {
        Ok(self
            .list_images()?
            .into_iter()
            .map(|listed| ListedImage {
                name: listed.name,
                digest: listed.digest,
                media_type: listed.media_type,
            })
            .collect())
    }

    fn delete_image(&self, name: &str) -> Result<(), String> {
        self.delete_image(name)
    }
}

/// Disk capacity and space available to unprivileged users.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Disk {
    pub size_bytes: u64,
    pub free_bytes: u64,
}

impl Disk {
    /// Whether disk usage exceeds [`HIGH_PERCENT`].
    pub fn full(self) -> bool {
        self.excess_bytes().is_some()
    }

    /// Used percent rounded up, counting root-reserved blocks as used (reads above `df`).
    pub fn used_percent(self) -> u64 {
        let used = u128::from(self.used_bytes()) * 100;
        let total = u128::from(self.size_bytes.max(1));
        u64::try_from(used.div_ceil(total)).unwrap_or(100).min(100)
    }

    fn low_free_bytes(self) -> u64 {
        self.size_bytes - self.size_bytes / 100 * LOW_PERCENT
    }

    fn excess_bytes(self) -> Option<NonZeroU64> {
        if self.used_bytes() <= self.size_bytes / 100 * HIGH_PERCENT {
            return None;
        }
        NonZeroU64::new(self.low_free_bytes().saturating_sub(self.free_bytes))
    }

    fn used_bytes(self) -> u64 {
        self.size_bytes.saturating_sub(self.free_bytes)
    }
}

/// A local containerd image grouped by manifest digest.
struct Cached {
    image: Image,
    tags: Vec<String>,
    size_bytes: u64,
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

/// Outcome of one [`collect`] pass across a local image store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collected {
    /// Disk usage was at or below [`HIGH_PERCENT`], so no images were queried or deleted.
    NotFull,
    /// Disk usage exceeded [`HIGH_PERCENT`] and `removed` unheld images were evicted.
    Pruned { removed: usize },
}

/// Evicts unheld LRU images from `store` in batches, re-checking `disk()` after each batch
/// while disk usage remains above [`HIGH_PERCENT`] so shared-layer overcounting still converges.
pub fn collect<S: ImageStore, U: Ord>(
    store: &S,
    mut disk: impl FnMut() -> Result<Disk, String>,
    last_used: impl Fn(&Image) -> Option<U>,
    held: &Held,
) -> Result<Collected, String> {
    let mut current = disk()?;
    if current.excess_bytes().is_none() {
        return Ok(Collected::NotFull);
    }
    let candidates = eviction_candidates(list_cached(store)?, &last_used, held);
    let mut next = 0_usize;
    while let Some(excess) = current.excess_bytes()
        && let [first, rest @ ..] = &candidates[next..]
    {
        let take = batch_len(excess, first, rest).get();
        remove_cached(store, &candidates[next..next + take])?;
        next += take;
        current = disk()?;
    }
    Ok(Collected::Pruned { removed: next })
}

fn eviction_candidates<U: Ord>(
    cached: Vec<Cached>,
    last_used: &impl Fn(&Image) -> Option<U>,
    held: &Held,
) -> Vec<Cached> {
    let mut candidates: Vec<Cached> = cached
        .into_iter()
        .filter(|cached| !held.holds(cached))
        .collect();
    candidates.sort_by_cached_key(|cached| (last_used(&cached.image), cached.image.clone()));
    candidates
}

fn batch_len(excess: NonZeroU64, first: &Cached, rest: &[Cached]) -> NonZeroUsize {
    let mut freed_bytes = first.size_bytes;
    let mut take = NonZeroUsize::MIN;
    for entry in rest {
        if freed_bytes >= excess.get() {
            break;
        }
        freed_bytes = freed_bytes.saturating_add(entry.size_bytes);
        take = take.saturating_add(1);
    }
    take
}

fn list_cached<S: ImageStore>(store: &S) -> Result<Vec<Cached>, String> {
    let mut by_digest: BTreeMap<Image, Vec<String>> = BTreeMap::new();
    for listed in store.list_images()? {
        if !crate::MANIFEST_TYPES.contains(&listed.media_type.as_str()) {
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
        let Some(info) = store.get_image(first)? else {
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

fn remove_cached<S: ImageStore>(store: &S, evicted: &[Cached]) -> Result<(), String> {
    for entry in evicted {
        for tag in &entry.tags {
            store.delete_image(tag)?;
        }
    }
    Ok(())
}
