use std::time::Duration;

// The pauses between attempts after a link ends before its answer is whole.
pub const AGAIN: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_mins(1),
    Duration::from_mins(2),
];

pub enum Attempt<T, C> {
    Done(T),
    Cut { reason: String, at: C },
}

/// Only consecutive cuts without progress spend a request's retry budget.
#[derive(Default)]
pub struct Retries {
    cuts: usize,
}

impl Retries {
    pub fn progress(&mut self) {
        self.cuts = 0;
    }

    pub fn delay(&mut self) -> Option<Duration> {
        let &delay = AGAIN.get(self.cuts)?;
        self.cuts += 1;
        Some(delay)
    }
}

pub fn run<T, C>(
    mut request: impl FnMut(&mut (dyn FnMut() + Send)) -> Result<Attempt<T, C>, String>,
    mut wait: impl FnMut(&str, Duration, usize),
) -> Result<Attempt<T, C>, String> {
    let mut retries = Retries::default();
    loop {
        let result = request(&mut || retries.progress())?;
        let Attempt::Cut { reason, .. } = &result else {
            return Ok(result);
        };
        let Some(delay) = retries.delay() else {
            return Ok(result);
        };
        wait(reason, delay, retries.cuts + 1);
    }
}
