#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

mod entry;
mod live;
#[path = "../../src/wait.rs"]
mod wait;
