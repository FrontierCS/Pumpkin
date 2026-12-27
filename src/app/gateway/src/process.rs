//! A command's stream on a sandbox session, from reservation through its reported exit.

use std::io;
use std::mem::DropGuard;
use std::sync::Arc;
use std::time::Duration;

use schema::sandbox::{Launch, ToSandbox};
use stdx::time::Clock;

use super::{Bound, Process, Route, Session};

impl<C: Clock> Session<C> {
    /// Starts a command. Its [`crate::Arrival::Exited`] names the returned process.
    pub fn start(&mut self, launch: Launch, by: Duration) -> io::Result<Process> {
        let (process, send) = self.prepare_start(by)?;
        send(launch, by)?;
        Ok(process)
    }

    /// Reserves a command's process handle without starting it. The sender may run on another
    /// thread while the owner handles arrivals. Its deadline, a time on the session's clock, bounds
    /// sending the command and awaiting confirmation. Dropping the sender releases its unused
    /// stream. Dropping the session ends the connection even if the sender still exists.
    pub fn prepare_start(
        &mut self,
        by: Duration,
    ) -> io::Result<(
        Process,
        impl FnOnce(Launch, Duration) -> io::Result<()> + use<C>,
    )> {
        let (stream, replies) = self.shared.open(Route::Start, self.by(by))?;
        let process = Process {
            session: self.id,
            stream,
        };
        let shared = DropGuard::new(Arc::clone(&self.shared), move |shared| shared.close(stream));
        let clock = self.clock.clone();
        let send = move |launch, by| {
            let by = Bound { clock: &clock, by };
            shared.send(&ToSandbox::Start { stream, launch }, &[], by)?;
            shared.done(&replies, by)?;
            // The reader removes a running command's route at its exit.
            DropGuard::dismiss(shared);
            Ok(())
        };
        Ok((process, send))
    }

    /// Kills `process`'s group ([`ToSandbox::Kill`]), whose exit then arrives as any other's.
    ///
    /// # Panics
    ///
    /// Panics if `process` was started on another session.
    pub fn kill(&mut self, process: Process, by: Duration) -> io::Result<()> {
        let Process { session, stream } = process;
        if session != self.id {
            unreachable!(
                "the command on stream {stream} was killed on a session other than the one it was \
                 started on, though `kill`'s contract requires that one"
            )
        }
        self.shared.request(
            |request| ToSandbox::Kill {
                stream: request,
                command: stream,
            },
            self.by(by),
        )
    }
}
