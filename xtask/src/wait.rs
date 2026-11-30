//! Reads progress output from `pumpkin wait` and `pumpkin reap` for `cargo xtask live`.

/// Whether `line`, from `pumpkin wait`, says that a lease an agent holds is ready, as Pumpkin's
/// `progress::milestones` says it: `<grant> lease <n> of agent <m> ready`, then ` with <GPUs>` for
/// a lease of GPUs. A lease that a call's target holds says `of job <j>` instead and is not
/// counted, so a caller counts only the leases of its run's agents.
pub(crate) fn lease_ready(line: &str) -> bool {
    let Some((_, after)) = line.split_once(" lease ") else {
        return false;
    };
    let number = |word: Option<&str>| {
        word.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut words = after.split(' ');
    number(words.next())
        && words.next() == Some("of")
        && words.next() == Some("agent")
        && number(words.next())
        && words.next() == Some("ready")
        && matches!(words.next(), None | Some("with"))
}

/// Checks that `pumpkin reap` names at least one failed run and omits this run's ID.
pub(crate) fn others_failed(stderr: &str, id: &str) -> bool {
    let named: Vec<&str> = (stderr.split("run ").skip(1))
        .filter_map(|after| {
            let run = after
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .next()?;
            let parts: Vec<&str> = run.split('-').collect();
            // A run's id: its start's day and time, then 8 random hex digits.
            let shaped = matches!(parts[..], [day, time, random]
                if day.len() == 8 && time.len() == 6 && random.len() == 8
                    && run.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()));
            shaped.then_some(run)
        })
        .collect();
    !named.is_empty() && !named.contains(&id)
}
