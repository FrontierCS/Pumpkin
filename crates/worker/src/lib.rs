//! Each job and final call has an isolated interpreter. The host controls its
//! execution slices and owns the target that receives its requests.

mod wire;

#[cfg(not(target_arch = "wasm32"))]
mod check;
#[cfg(target_arch = "wasm32")]
#[expect(
    unsafe_code,
    reason = "the guest imports host byte transfers and exports the evaluator"
)]
mod guest;
#[cfg(not(target_arch = "wasm32"))]
mod machine;
#[cfg(not(target_arch = "wasm32"))]
pub use check::check;
#[cfg(not(target_arch = "wasm32"))]
pub use machine::{BODY_FUEL, Body, Program, Step, Waiting};
pub use wire::{Answer, Context, Invocation, MESSAGE_BYTES, Request};
