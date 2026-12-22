//! The process control `std` lacks.
//!
//! A child gets only what of this process's environment its caller states ([`command`]). It
//! either runs to its end within the bound that its caller states ([`run`]), or runs on its own,
//! followed by its caller ([`spawn`]).

mod children;
mod command;
mod failure;
mod run;
mod runs;

pub use children::{
    kill_group, spawn, spawn_group, terminate_group, terminate_groups, try_wait_any,
};
pub use command::{Environment, command, shown};
pub use failure::Failure;
pub use run::{Bound, Echo, Run, Stream, printed, run};
pub use runs::{Runs, Tag, follow};
