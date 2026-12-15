//! The runs' records.
//!
//! A run's record is evidence, and the controller's may be its only copy, so no shortage of room
//! removes it. It lasts until the run's member has copied it whole. After that it lasts
//! `KEPT_DAYS` days from the last copy. The controller keeps the run's tree as long, to run it
//! again.

use std::time::SystemTime;

use crate::KEPT;

/// A run's job, `jobs/<id>/`, and the run's record, as a prune observed them.
#[derive(Clone, Debug)]
pub struct Record {
    /// When the run's member last copied its record whole, if they have.
    pub copied: Option<SystemTime>,
    /// Whether the run's job runs, which its directory in tmpfs shows.
    pub running: bool,
    /// Whether the run's record is there.
    pub recorded: bool,
}

impl Record {
    /// The caller must verify the copy and cleanup under the record lock.
    pub fn expired(&self, now: SystemTime) -> bool {
        self.recorded && !self.running && self.copied.is_some_and(|at| crate::past(at, KEPT, now))
    }
}
