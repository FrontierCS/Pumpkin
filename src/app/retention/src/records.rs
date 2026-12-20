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
    /// When its member last copied the record, if a prune at `now` removes it: the record is
    /// there, its job no longer runs, and its member last copied it more than `KEPT_DAYS` days
    /// before `now`. The caller checks under the record's lock that the copy is still current and
    /// nothing holds the record.
    pub fn expired(&self, now: SystemTime) -> Option<SystemTime> {
        (self.copied)
            .filter(|&copied| self.recorded && !self.running && crate::past(copied, KEPT, now))
    }
}
