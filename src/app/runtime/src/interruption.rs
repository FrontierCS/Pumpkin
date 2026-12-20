//! What stops a run short of its outcome: a signal that the process notes, or a failure.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::Failure;

/// A signal that interrupts a run, by its name, as a run's `outcome.json` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Signal {
    #[serde(rename = "SIGINT")]
    Int,
    #[serde(rename = "SIGTERM")]
    Term,
    #[serde(rename = "SIGHUP")]
    Hup,
}

impl Signal {
    fn name(self) -> &'static str {
        match self {
            Self::Int => "SIGINT",
            Self::Term => "SIGTERM",
            Self::Hup => "SIGHUP",
        }
    }
}

/// The first signal caught for this run.
pub fn signal() -> Option<Signal> {
    let signal = stdx::signal::caught()?;
    let interrupting = match signal {
        rustix::process::Signal::INT => Signal::Int,
        rustix::process::Signal::TERM => Signal::Term,
        rustix::process::Signal::HUP => Signal::Hup,
        // Another signal the process catches is no run's to heed.
        _ => return None,
    };
    Some(interrupting)
}

pub fn check() -> Result<(), Stopped> {
    signal().map_or(Ok(()), |signal| Err(Stopped::Interrupted(signal)))
}

/// Checks for a signal before publishing, and lets a provider waiting for a lock check again.
pub fn publish<T>(
    call: impl FnOnce(&dyn Fn() -> bool) -> Result<T, provider::PublishError>,
    context: fmt::Arguments<'_>,
) -> Result<T, Stopped> {
    check()?;
    let result = call(&|| signal().is_some());
    // A signal can also interrupt a registry or asset transfer inside the call.
    check()?;
    result.map_err(|error| Stopped::Failed(format!("{context}: {error}")))
}

/// Why a run stopped without an outcome, as its `outcome.json` records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stopped {
    Failed(String),
    Interrupted(Signal),
}

impl From<String> for Stopped {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl Failure for Stopped {
    fn and(self, error: &str) -> Self {
        Self::Failed(match self {
            Self::Failed(reason) => format!("{reason}; {error}"),
            Self::Interrupted(signal) => format!("{} interrupted the run; {error}", signal.name()),
        })
    }
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(reason) => write!(f, "failed: {reason}"),
            Self::Interrupted(signal) => write!(f, "was interrupted by {}", signal.name()),
        }
    }
}
