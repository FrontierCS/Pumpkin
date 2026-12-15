//! Jobs whose provider only needs to build a command and interpret its reply.

use std::time::Duration;

use super::{Allocation, Command, Job, Output, Pending, Step};
use crate::SandboxId;

struct Steps<F>(F);

impl<T, F: FnMut(Duration, Option<Output>) -> Step<T>> Job<T> for Steps<F> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<T> {
        (self.0)(now, output)
    }
}

pub fn ready<'a, T: 'a>(result: T) -> Pending<'a, T> {
    let mut result = Some(result);
    Box::new(Steps(move |_, _| {
        let Some(result) = result.take() else {
            unreachable!("a job returns only once")
        };
        Step::Done(result)
    }))
}

pub enum Limit {
    By(Duration),
    Within(Duration),
}

pub enum Completed<T> {
    Done(T),
    /// Record the allocation before returning even a failed launch.
    Claim(Allocation, T),
}

/// Run one command. `send` receives its absolute deadline and `finish`
/// receives its result even if the process could not be started.
pub fn call<'a, T: 'a>(
    limit: Limit,
    send: impl FnOnce(Duration) -> Command + 'a,
    finish: impl FnOnce(Output) -> Completed<T> + 'a,
) -> Pending<'a, T> {
    enum Call<S, F, T> {
        Send(S, F),
        Await(F),
        Return(T),
        Finished,
    }
    let mut call = Call::Send(send, finish);
    Box::new(Steps(move |now: Duration, output| {
        match (std::mem::replace(&mut call, Call::Finished), output) {
            (Call::Send(send, finish), None) => {
                call = Call::Await(finish);
                let by = match limit {
                    Limit::By(by) => by,
                    Limit::Within(timeout) => now.saturating_add(timeout),
                };
                Step::Run(send(by))
            }
            (Call::Await(finish), Some(output)) => match finish(output) {
                Completed::Claim(allocation, result) => {
                    call = Call::Return(result);
                    Step::Claim(allocation)
                }
                Completed::Done(result) => Step::Done(result),
            },
            (Call::Return(result), None) => Step::Done(result),
            _ => unreachable!("only a pending command takes one response"),
        }
    }))
}

pub enum Lookup {
    Found(SandboxId),
    RetryAfter(Duration),
}

/// Locate a launch whose reply was lost. Each `send` receives the same absolute deadline.
/// Only the provider can verify ownership and decide whether to retry.
pub fn locate<'a>(
    timeout: Duration,
    mut expired: String,
    send: impl Fn(Duration) -> Command + 'a,
    mut read: impl FnMut(Output) -> Result<Lookup, String> + 'a,
) -> Pending<'a, Result<SandboxId, String>> {
    let mut deadline = None;
    Box::new(Steps(move |now: Duration, output| {
        let by = *deadline.get_or_insert_with(|| now.saturating_add(timeout));
        if now >= by {
            return Step::Done(Err(std::mem::take(&mut expired)));
        }
        let Some(output) = output else {
            return Step::Run(send(by));
        };
        match read(output) {
            Ok(Lookup::Found(id)) => Step::Done(Ok(id)),
            Ok(Lookup::RetryAfter(delay)) => Step::Sleep(by.min(now.saturating_add(delay))),
            Err(why) => Step::Done(Err(why)),
        }
    }))
}
