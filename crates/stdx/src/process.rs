//! The process control `std` lacks.
//!
//! [`command`] gives the child only the environment its caller states. A bounded run can
//! wait for its child ([`run`]) or let the caller's event loop drive it ([`Running`]).
//! [`spawn`] leaves the child's lifetime to its caller.

use std::time::Duration;

mod children;
mod command;
mod failure;
mod run;
mod watch;

pub use children::{
    exit_descriptor, kill_group, spawn, spawn_group, terminate_group, terminate_groups,
    try_wait_any, wait_any,
};
pub use command::{Environment, command, shown};
pub use failure::Failure;
pub use run::{
    Bound, Echo, Run, Running, Runs, Source, Started, Stream, printed, run, run_interruptible,
};
pub use watch::Channel;

const FIRST_PAUSE: Duration = Duration::from_millis(1);

// The longest pause between checks that a command has ended. A command that starts a process of
// its own takes milliseconds at least, so ending up to 10 ms after it is noise beside it, and the
// checks wake this thread at most 100 times a second.
const MAX_PAUSE: Duration = Duration::from_millis(10);
