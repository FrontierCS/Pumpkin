//! The marked blocks of Pumpkin's Markdown guides, which code keeps current.
//!
//! An `include` block, from `<!-- include: <target> -->` to `<!-- endinclude -->`, shows a
//! source excerpt, which [`refresh_includes`] copies in. A `snapshot` block, from
//! `<!-- snapshot: <name> -->` to `<!-- endsnapshot -->`, shows a test's expected output, which
//! [`assert_snapshot`] compares and, with `UPDATE_EXPECT` set, rewrites. Each holds one fenced
//! block or pipe table after a `<!-- prettier-ignore -->` line, so that formatting the guide
//! leaves the text as the code wrote it. [`edit`] rewrites a guide that several processes may
//! update at once.

mod edit;
mod include;
mod markdown;
mod snapshot;

pub use edit::edit;
pub use include::refresh_includes;
pub use snapshot::{assert_containerd_snapshot, assert_snapshot, read_snapshot};

pub fn snapshots(text: &str) -> Result<impl Iterator<Item = (usize, &str)>, String> {
    Ok(markdown::blocks(text)?
        .into_iter()
        .filter(|block| block.kind == markdown::Kind::Snapshot)
        .map(|block| (block.line, block.name)))
}
