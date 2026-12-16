#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "failed invariants stop a simulation"
)]

mod language;
mod offers;
mod record_copy;
mod simulation;
