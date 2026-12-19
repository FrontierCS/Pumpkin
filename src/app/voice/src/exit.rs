//! How `pumpkin` and `pumpkin-admin` end: [`Exit`] is the status that `main` returns.

use std::process::{ExitCode, Termination};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    /// The command did what it was asked. `view` never exits so: it serves until a signal stops
    /// it.
    Success = 0,
    /// An error, which a `pumpkin:` line on the standard error explains. For `wait` and
    /// `run --wait`, also a run that failed, was interrupted or was lost; for `pumpkin-admin
    /// check`, also a problem that it found.
    Failure = 1,
    /// A usage error.
    Usage = 2,
    /// An outcome short of success: for `wait` and `run --wait`, a run that finished without a
    /// result; for `cancel`, and for `reap` when nothing else failed, a provider that they can't
    /// reach, which they name, so what a run left there may remain.
    Partial = 3,
}

impl Exit {
    pub const fn code(self) -> u8 {
        self as u8
    }
}

impl Termination for Exit {
    fn report(self) -> ExitCode {
        ExitCode::from(self.code())
    }
}
