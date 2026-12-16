//! A run's driver. The core decides one timestamped event at a time.
//! The supervisor records that decision before acting on it. The event loop
//! and simulator in `execution` share the same sandbox and model protocols.

use route::Serving;
use schema::workflow::ByRole;
use stdx::time::SIGNAL_CHECK as LOOK;

mod body;
mod budget;
pub mod build;
#[cfg(all(target_os = "linux", feature = "live"))]
mod driver;
mod execution;
#[cfg(all(target_os = "linux", feature = "live"))]
mod host;
mod interruption;
mod log;
mod model;
mod op;
mod price;
#[cfg(all(target_os = "linux", feature = "live"))]
mod read_error;
mod record;
mod sandbox;
mod scoped;
#[cfg(all(target_os = "linux", feature = "live"))]
mod sources;
pub mod task;
mod turn;

pub use budget::{Budgets, budgets};
#[cfg(all(target_os = "linux", feature = "live"))]
pub use driver::*;
pub use execution::{
    AgentWork, ListenerOperation, ModelOperation, Observation, ReapCrash, Schedule, SessionCommand,
    Simulation, SimulationCall, SimulationEvent, SimulationFault, SimulationHost,
    SimulationRecovery, SimulationRun, SimulationScript, SimulationSubmission, SimulationTurn,
    TreeOperation, simulate, simulate_hosts, simulate_runs, simulate_schedule,
};
pub use interruption::{Signal, Stopped};
use log::Entry;
pub use log::{CallerName, Direction, returned_values};
pub use price::{TokenPrices, Tokens};
pub use record::settled;

/// The upstreams that serve each role's model route, one for each entry in the route's order, and
/// the budgets that bound what the roles spend through them ([`budgets`]).
pub struct ModelRoutes<'s> {
    pub servings: &'s ByRole<Vec<Serving>>,
    pub budgets: Budgets,
}

fn failed_also<T, E: Failure>(outcome: Result<T, E>, then: Result<(), String>) -> Result<T, E> {
    match (outcome, then) {
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(error)) => Err(E::from(error)),
        (Err(stopped), Err(error)) => Err(stopped.and(&error)),
    }
}

trait Failure: From<String> {
    fn and(self, error: &str) -> Self;
}

impl Failure for String {
    fn and(self, error: &str) -> Self {
        format!("{self}; {error}")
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
