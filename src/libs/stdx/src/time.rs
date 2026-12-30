//! A clock that a component reads time by, which its owner injects, so that a test can script it.
//!
//! A time on a clock is the time since the clock's origin, and a deadline is such a time. The
//! machine's clock on Linux is `Machine`. A test may give one that moves only as the test says.
//! A wait on the machine's timers then reads it again every [`Clock::look`].

use std::time::{Duration, Instant, SystemTime};

/// A clock: its monotonic time, its wall-clock time, and how often a wait reads it again.
///
/// Every clone reads the same time.
// The monotonic and the wall-clock time behind one interface, which a simulator implements, as
// TigerBeetle's `Time`:
// https://github.com/tigerbeetle/tigerbeetle/blob/68958eb757747d0fc96a79d1f9c2fa6766b67b48/src/stdx/time.zig#L15-L38
pub trait Clock: Clone {
    /// The time since the clock's origin, which never goes back.
    fn now(&self) -> Duration;

    /// The wall-clock time now, which may jump.
    fn realtime(&self) -> SystemTime;

    /// The longest that one wait on the machine's timers may block before it reads this clock
    /// again. None where the clock moves with those timers, so that the time left bounds the wait.
    fn look(&self) -> Option<Duration>;
}

/// The machine's monotonic clock, whose origin the kernel sets, at its boot.
#[derive(Clone, Copy, Debug)]
pub struct Machine;

impl Clock for Machine {
    fn now(&self) -> Duration {
        // `Instant`'s clock on Linux, which `Instant` doesn't give as a time since its origin.
        let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let Ok(now) = Duration::try_from(now) else {
            unreachable!("the monotonic clock read before its origin: {now:?}")
        };
        now
    }

    fn realtime(&self) -> SystemTime {
        SystemTime::now()
    }

    fn look(&self) -> Option<Duration> {
        None
    }
}

/// The time left until `at`, a time on `clock`.
///
/// It is never zero: `None` once `at` has passed, and [`Duration::MAX`] if `at` is past what the
/// machine's clock can hold, and so never reached, as [`crate::Deadline::remaining`] gives.
pub fn left(clock: &impl Clock, at: Duration) -> Option<Duration> {
    let left = (at.checked_sub(clock.now())).filter(|left| !left.is_zero())?;
    Some(match Instant::now().checked_add(left) {
        Some(_) => left,
        None => Duration::MAX,
    })
}

/// The wall-clock time at `at`, a time on `clock`, or now if `at` has passed.
///
/// It is counted from now, since the two clocks part when the machine sleeps or its clock is set.
pub fn realtime_at(clock: &impl Clock, at: Duration) -> SystemTime {
    clock.realtime() + left(clock, at).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Clock for (Duration, SystemTime) {
        fn now(&self) -> Duration {
            self.0
        }

        fn realtime(&self) -> SystemTime {
            self.1
        }

        fn look(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn a_time_to_come_is_as_far_off_by_either_clock() {
        const HOUR: Duration = Duration::from_hours(1);
        let (began, now) = (SystemTime::UNIX_EPOCH + 1000 * HOUR, 2 * HOUR);
        let (slept, set_back) = (began + 10 * HOUR, began - 10 * HOUR);
        for realtime in [slept, set_back] {
            assert_eq!(realtime_at(&(now, realtime), 5 * HOUR), realtime + 3 * HOUR);
        }
    }
}
