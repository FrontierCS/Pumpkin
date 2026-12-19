//! Engine tests: BuildKit builder, OCI registry client, and image pruning.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

mod buildkit;
mod prune;
mod registry;
