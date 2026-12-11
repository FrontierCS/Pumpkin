use std::io;
use std::sync::mpsc::Sender;
use std::time::Duration;

use carrier::{Carried, ReadOutcome};
use schema::frame;
use schema::sandbox::{Hello, HelloReply, OpPayloadLimit};
use stdx::time::Clock;

use crate::{Arrival, Bound, Session, Until, context};

const POLL: Duration = Duration::from_millis(10);

impl<C: Clock> Session<C> {
    /// Opens the session on `carried`: reads the sandbox's hello by `by` on `clock` and replies.
    ///
    /// Fails with `TimedOut` at `by`, `Other` if `stopped` returns true, and `InvalidData` on a
    /// bad hello (after sending a refusal).
    pub fn open<T: Send + 'static>(
        carried: Carried,
        (clock, by): (&C, Duration),
        ops: Option<OpPayloadLimit>,
        models: bool,
        arrivals: Sender<T>,
        wrap: impl Fn(Arrival) -> T + Send + 'static,
        stopped: impl Fn() -> bool,
    ) -> io::Result<Self>
    where
        C: Send + Sync + 'static,
    {
        let by = Bound { clock, by };
        let hello = read_hello(&carried, by, &stopped);
        let Hello { gpus } = hello.map_err(|error| refuse(&carried, by, error))?;
        if stopped() {
            return Err(stop_error());
        }
        welcome(&carried, by)?;
        // `arrivals` is unbounded so the reader never stalls; the protocol bounds queued items to
        // one op, `MAX_MODEL_REQUESTS_IN_FLIGHT` model requests, command exits, and the end.
        let send = move |arrival| {
            let _ = arrivals.send(wrap(arrival));
        };
        Self::new(clock.clone(), carried, gpus, ops, models, Box::new(send))
    }
}

fn stop_error() -> io::Error {
    // Use `Other`, not `Interrupted`, because a stop is final and non-retryable.
    io::Error::other(
        "the session's opening was stopped before the sandbox's hello: expected its hello before \
         the stop",
    )
}

fn read_hello(
    carried: &Carried,
    by: Bound<'_, impl Clock>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Hello> {
    let hello = match carried.read_until(
        || by.wait().map(|wait| wait.min(POLL)),
        stopped,
        |reader| schema::sandbox::read_hello(reader),
    ) {
        ReadOutcome::Stopped => return Err(stop_error()),
        ReadOutcome::Done(hello) => hello,
    };
    match hello {
        Ok(Some(hello)) => Ok(hello),
        Ok(None) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the sandbox closed the connection before its hello: expected it to open its session \
             with one",
        )),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the sandbox closed the connection inside its first frame: expected a whole hello",
        )),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the sandbox sent no hello by the deadline: expected its sandboxd to send one as its \
             connection opens, as a sandboxd built from the same Pumpkin does",
        )),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(error),
        Err(error) => Err(context("the sandbox's hello can't be read", &error)),
    }
}

fn refuse(carried: &Carried, by: Bound<'_, impl Clock>, error: io::Error) -> io::Error {
    // Only a bad hello gets a refusal; after other errors stream framing is untrustworthy.
    if error.kind() != io::ErrorKind::InvalidData {
        return error;
    }
    let message = error.to_string();
    let reason = format!("the gateway refused the session: {message}");
    let _ = frame::write(
        &mut Until {
            connection: carried,
            by,
        },
        &HelloReply::Refused { message },
        &[],
    );
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn welcome(carried: &Carried, by: Bound<'_, impl Clock>) -> io::Result<()> {
    let mut until = Until {
        connection: carried,
        by,
    };
    frame::write(&mut until, &HelloReply::Accepted, &[]).map_err(|error| {
        if error.kind() != io::ErrorKind::TimedOut {
            return context("the answer to the sandbox's hello can't be sent", &error);
        }
        io::Error::new(
            io::ErrorKind::TimedOut,
            "the deadline passed before the sandbox's hello was answered: expected time left to \
             answer it",
        )
    })
}
