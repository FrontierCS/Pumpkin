use std::time::Duration;

// The pauses between attempts after a link ends before its answer is whole.
pub(super) const AGAIN: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_mins(1),
    Duration::from_mins(2),
];

pub(super) enum Attempt<T, C> {
    Done(T),
    Cut { reason: String, at: C },
}

// Only consecutive cuts without progress spend the retry budget.
pub(super) fn run<T, C>(
    mut request: impl FnMut(&mut (dyn FnMut() + Send)) -> Result<Attempt<T, C>, String>,
    mut wait: impl FnMut(&str, Duration, usize),
) -> Result<Attempt<T, C>, String> {
    let mut cuts = 0;
    loop {
        let result = request(&mut || cuts = 0)?;
        let Attempt::Cut { reason, .. } = &result else {
            return Ok(result);
        };
        let Some(&delay) = AGAIN.get(cuts) else {
            return Ok(result);
        };
        cuts += 1;
        wait(reason, delay, cuts + 1);
    }
}
