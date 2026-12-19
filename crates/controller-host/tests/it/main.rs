//! The parts of the controller's host that tests compile themselves, as the crate keeps them
//! private.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

mod controller_instance;
mod gateway_ports;
mod targets;
mod upgrades;
