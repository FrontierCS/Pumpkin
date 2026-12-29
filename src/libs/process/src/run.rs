//! Commands run to their ends within the bounds that their callers state.

use std::os::unix::process::CommandExt as _;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use stdx::Deadline;

use super::{Failure, command, failure, watch};

/// When [`run`] kills a command that hasn't ended.
#[derive(Clone, Copy, Debug)]
pub enum Bound {
    /// This long after it starts.
    Within(Duration),
    /// At this deadline, however late the command starts: one whose deadline has passed never
    /// starts.
    By(Deadline),
}

/// How [`run`] runs a command.
#[must_use]
#[derive(Clone, Copy)]
pub struct Run<'a> {
    bound: Bound,
    input: Option<&'a [u8]>,
    name: Option<&'a str>,
    interruptible: bool,
    watched: &'a dyn Fn(&[u8]),
}

impl<'a> Run<'a> {
    /// A run killed at `bound`, with no standard input.
    pub fn new(bound: Bound) -> Self {
        Self {
            bound,
            input: None,
            name: None,
            interruptible: false,
            watched: &|_| {},
        }
    }

    /// With `input` on the command's standard input, which then closes, though the command may
    /// read none of it.
    pub fn input(self, input: &'a [u8]) -> Self {
        Self {
            input: Some(input),
            ..self
        }
    }

    pub fn interruptible(self) -> Self {
        Self {
            interruptible: true,
            ..self
        }
    }

    pub fn watched(self, watched: &'a dyn Fn(&[u8])) -> Self {
        Self { watched, ..self }
    }

    /// Named `name` by its [`Failure`], in place of the command's program and the words after it,
    /// up to two, before the first option.
    pub fn named(self, name: &'a str) -> Self {
        Self {
            name: Some(name),
            ..self
        }
    }
}

/// Runs `command` to its end as `how` says, and gives its output if it exits with 0.
///
/// The command leads a process group of its own, and what is left of the group is killed when the
/// command exits, at its bound, or once a stream passes `MAX_CAPTURED_BYTES`. A command whose bound
/// leaves it no time doesn't start, and one outlives this process if it dies.
///
/// # Panics
///
/// Panics if `how`'s bound is never reached, as one past what the clock can hold is.
pub fn run(command: &mut Command, how: Run<'_>) -> Result<Output, Failure> {
    let Run {
        bound,
        input,
        name,
        interruptible,
        watched,
    } = how;
    let name = name.map_or_else(|| command::name(command), str::to_owned);
    let by = match bound {
        Bound::Within(timeout) => Deadline::after(timeout),
        Bound::By(by) => by,
    };
    let Some(left) = by.remaining() else {
        return Err(Failure::Unended {
            name,
            bound,
            started: false,
        });
    };
    assert!(
        left < Duration::MAX,
        "the bound of a run of `{name}` is past what the clock can hold, so it is never reached: \
         expected one that is, as a run that is to outlive any bound starts by `spawn`"
    );
    command
        .stdin(input.map_or_else(Stdio::null, |_| Stdio::piped()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    #[expect(clippy::disallowed_methods, reason = "the child is watched to its end")]
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Err(failure::unstarted(command, name, error)),
    };
    let given_up = || by.remaining().is_none() || interruptible && stdx::signal::caught().is_some();
    match watch::to_end(child, given_up, input.unwrap_or_default(), watched) {
        Ok(Some(output)) if output.status.success() => Ok(output),
        Ok(Some(output)) => Err(Failure::Exited { name, output }),
        Ok(None) => Err(Failure::Unended {
            name,
            bound,
            started: true,
        }),
        Err(error) => Err(Failure::Unwatched { name, error }),
    }
}

/// What `output`'s command printed on its standard output, as text, less one trailing `\n`, then
/// one trailing `\r`, as xshell's `read` gives it; an error if it isn't UTF-8.
// https://github.com/matklad/xshell/blob/9a405946ecbbfe50fe4a7229bd764194154e4ce6/src/lib.rs#L991-L998
pub fn printed(output: Output) -> Result<String, String> {
    let mut printed = String::from_utf8(output.stdout).map_err(|error| {
        let error = error.utf8_error();
        format!("the standard output isn't UTF-8: {error}: expected text")
    })?;
    for end in ['\n', '\r'] {
        if printed.ends_with(end) {
            printed.pop();
        }
    }
    Ok(printed)
}
