use std::fs::File;
use std::io;
use std::time::{Duration, Instant, SystemTime};

use stdx::time::Clock;

/// Clock and persistence operations for a driver.
pub trait Host {
    type Clock: Clock + 'static;

    /// The clock of a run that starts now.
    fn start(&self) -> Self::Clock;

    /// Makes what was written to `file`, a file or directory of a run's record, last through a
    /// crash of the machine, as far as `durable` says. A failure may lose what was written to
    /// `file` since its last sync that succeeded.
    fn sync(&self, file: &File, durable: Durable) -> io::Result<()>;

    /// Whether the run log and model files may use the kernel's fdatasync directly in place of
    /// [`sync`](Self::sync) with [`Durable::Data`].
    fn kernel_data_sync(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Durable {
    /// Its data, and what of its metadata reading the data back needs, such as its size, as
    /// `fdatasync` makes last.
    Data,
    /// Its data and all its metadata, and a directory's entries, as `fsync` makes last.
    All,
}

#[derive(Clone, Copy, Debug)]
pub struct System;

impl Host for System {
    type Clock = SystemClock;

    fn start(&self) -> SystemClock {
        SystemClock {
            start: Instant::now(),
        }
    }

    fn sync(&self, file: &File, durable: Durable) -> io::Result<()> {
        match durable {
            Durable::Data => file.sync_data(),
            Durable::All => file.sync_all(),
        }
    }

    fn kernel_data_sync(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
    start: Instant,
}

impl stdx::time::Clock for SystemClock {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn realtime(&self) -> SystemTime {
        SystemTime::now()
    }

    fn look(&self) -> Option<Duration> {
        None
    }
}
