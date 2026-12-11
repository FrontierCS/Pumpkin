//! How a session opens: on a connection that a carrier has bound to one sandbox, the sandbox says
//! its hello, and the gateway answers it.

use std::io::{self, Read};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use carrier::Carried;
use schema::frame;
use schema::sandbox::{Hello, HelloReply, OpPayloadLimit};
use stdx::time::Clock;

use crate::{Arrival, Bound, Session, Until, context};

// How long a wait for the hello sleeps between looks at its stop and its deadline.
const POLL: Duration = Duration::from_millis(10);

impl<C: Clock> Session<C> {
    /// Opens the session on `carried`, which a carrier bound to one sandbox: accepts the sandbox's
    /// hello by `by`, a time on `clock`, which times the session's requests too.
    ///
    /// `ops` limits an op's payload, none for a session that takes no ops, and `models` says
    /// whether it takes model requests. The reader thread sends each arrival, as `wrap` makes it,
    /// to `arrivals`, until their receiver has gone. `stopped` is asked while the call waits, and
    /// once it says yes the call fails. No hello by `by` fails it with `TimedOut`, and a hello that
    /// is wrong, which the sandbox is told of, with `InvalidData`.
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
        welcome(&carried, by)?;
        // `arrivals` is unbounded, so the reader never waits on its owner; the protocol bounds what
        // a session leaves there: the op in flight, the model requests in flight, at most
        // `MAX_MODEL_REQUESTS_IN_FLIGHT`, the exit of each command the owner started, and the end.
        // An owner that has dropped its receiver hears nothing more, as it chose.
        let send = move |arrival| {
            let _ = arrivals.send(wrap(arrival));
        };
        Self::new(clock.clone(), carried, gpus, ops, models, Box::new(send))
    }
}

fn read_hello(
    carried: &Carried,
    by: Bound<'_, impl Clock>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Hello> {
    // Read without blocking, so that a stop and the deadline interrupt the wait; blocking again
    // after, as the session's reads carry none of its bounds.
    carried.set_nonblocking(true).map_err(|error| {
        context(
            "the sandbox's connection can't be made non-blocking",
            &error,
        )
    })?;
    let mut polled = Polled {
        carried,
        by,
        stopped,
        stop: None,
    };
    let hello = schema::sandbox::read_hello(&mut polled);
    carried
        .set_nonblocking(false)
        .map_err(|error| context("the sandbox's connection can't be made blocking", &error))?;
    // The stop's own error, which says what it stopped.
    if let Some(stop) = polled.stop {
        return Err(stop);
    }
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
        // Its message says why the gateway refuses the frame, as the sandbox is to be told.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(error),
        Err(error) => Err(context("the sandbox's hello can't be read", &error)),
    }
}

fn refuse(carried: &Carried, by: Bound<'_, impl Clock>, error: io::Error) -> io::Error {
    // Only a hello that is wrong is refused to the sandbox: after any other failure the connection
    // can't be trusted to carry an answer.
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

struct Polled<'a, C> {
    carried: &'a Carried,
    by: Bound<'a, C>,
    stopped: &'a dyn Fn() -> bool,
    // Kept apart from the error returned, which a reader of the frame may wrap, so that the stop is
    // told by where it came from, not by its kind.
    stop: Option<io::Error>,
}

impl<C: Clock> Read for Polled<'_, C> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match (&mut &*self.carried).read(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // Asked before each look; the stop is final, so its kind is `Other`:
                    // `Interrupted` would say that a retry may succeed.
                    if (self.stopped)() {
                        let stop = io::Error::other(
                            "the session's opening was stopped before the sandbox's hello: \
                             expected its hello before the stop",
                        );
                        let kind = stop.kind();
                        self.stop = Some(stop);
                        return Err(kind.into());
                    }
                    if self.by.left().is_none() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    thread::sleep(POLL);
                }
                read => return read,
            }
        }
    }
}
