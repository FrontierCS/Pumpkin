//! The controller's host: its end of each client's link ([`serve`]), the jobs that it runs
//! ([`job`]), and its install and units ([`host`]), with the check that `pumpkin-admin` makes of a
//! deployment ([`deployment`]).

pub mod deployment;
pub mod host;
pub mod job;
pub mod serve;
