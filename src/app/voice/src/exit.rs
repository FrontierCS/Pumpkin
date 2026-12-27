//! How `pumpkin` and `pumpkin-admin` end: [`Exit`] is the status that `main` returns.
//! docs/running.md says what each means.

use std::process::{ExitCode, Termination};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    Success = 0,
    Failure = 1,
    Usage = 2,
    Partial = 3,
}

impl Termination for Exit {
    fn report(self) -> ExitCode {
        ExitCode::from(self as u8)
    }
}
