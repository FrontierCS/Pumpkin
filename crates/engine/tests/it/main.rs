//! Engine tests: BuildKit builder, OCI registry client, and image pruning.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

mod buildkit;
mod prune;
mod registry;
