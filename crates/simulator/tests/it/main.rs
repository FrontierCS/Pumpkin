#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "failed invariants stop a simulation"
)]

mod language;
mod record_copy;
mod simulation;
