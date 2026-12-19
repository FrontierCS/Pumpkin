//! The client's half of a link to its controller: an `ssh` that runs the controller's `serve`,
//! and the requests that it sends and the answers that it reads over it.

use std::io::{self, BufReader, Read, Write};
use std::ops::ControlFlow;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::thread;

use controller_link::follow::{Finished, Follower, Output};
use controller_link::stream::{self, Head, Part, Unanswered, write_parts};
use controller_link::{cancel, record};
use controller_protocol::link::copy::CopyRequest;
use controller_protocol::link::store::{Missing, Put, PutAnswer};
use controller_protocol::link::{Ask, CancelAnswer, Hello, ReapRequest, Request};
use reap::Reaping;
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use schema::frame::{self, MAX_BODY_BYTES};
use serde::de::DeserializeOwned;

use crate::said::{Said, Saying, ssh_failed};

/// An `ssh` that runs [`command`], and its standard input and output, until the link is dropped,
/// which ends the `ssh`.
///
/// [`command`]: controller_protocol::link::command
pub(crate) struct Link {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    said: Arc<Saying>,
}

impl Link {
    /// Runs `ssh`, an `ssh` that runs [`command`]; an error says why it didn't start.
    ///
    /// [`command`]: controller_protocol::link::command
    pub(crate) fn start(mut ssh: Command) -> Result<Self, String> {
        // A pipe, never this process's own standard error. OpenSSH makes each of its standard
        // streams that isn't a terminal non-blocking, and blocking again only as it closes it,
        // which an `ssh` killed, or ended by a fatal error, never does. A write to a stream left
        // so fails with `WouldBlock`, in each process that shares it, as under `2>&1`.
        // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/ssh.c#L2234-L2251
        // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/channels.c#L514-L540
        // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/channels.c#L636-L645
        // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/clientloop.c#L2901-L2908
        let piped = Stdio::piped;
        let mut child = stdx::process::spawn(&mut ssh, piped(), piped(), piped())?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!(
                "a standard stream of the child is missing, though all are piped just above"
            )
        };
        let mut link = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            said: Arc::default(),
        };
        let said = Arc::clone(&link.said);
        let reader = thread::Builder::new().name("ssh-stderr".to_owned());
        match reader.spawn(move || said.keep(stderr)) {
            Ok(_) => Ok(link),
            Err(error) => {
                link.end();
                Err(format!(
                    "starting the thread that reads `ssh`'s standard error failed: {error}"
                ))
            }
        }
    }

    /// Reads `serve`'s hello: whether it is there, which [`Hello::Absent`] says it isn't.
    pub(crate) fn hello(&mut self) -> Result<bool, Unanswered> {
        Ok(match self.received("its hello")? {
            Hello::Serving => true,
            Hello::Absent => false,
        })
    }

    /// What the `ssh` wrote to its standard error before the link gave `error`, which ends it. An
    /// `ssh` that a cut ends says why last, so after [`Unanswered::Unreached`] this first waits
    /// for the `ssh` to end, but not for long.
    pub(crate) fn said(&mut self, error: &Unanswered) -> Said {
        let mut said = (self.said).taken(matches!(error, Unanswered::Unreached(_)));
        self.end();
        said.ssh_failed = matches!(self.child.wait(), Ok(status) if ssh_failed(status));
        said
    }

    fn end(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Sends one request and its body.
    pub(crate) fn send(&mut self, ask: &Ask, body: &[u8]) -> Result<(), Unanswered> {
        self.sent(ask, body)
    }

    /// Reads the answer once the whole request has been sent, or the message of its refusal.
    pub(crate) fn answer<R: Request>(&mut self) -> Result<Result<R::Answer, String>, Unanswered> {
        match self.received("the answer")? {
            Head::Refused { message } => Ok(Err(message)),
            Head::Answered(head) => R::received(head, &mut self.stdout).map(Ok),
        }
    }

    /// Reads the answer to a reap, once sent, as [`ReapRequest::read`] does.
    pub(crate) fn read_reap(
        &mut self,
        reported: impl FnMut(Reaping) -> Result<(), String>,
    ) -> Result<Result<(), String>, Unanswered> {
        ReapRequest::read(&mut self.stdout, reported)
    }

    pub(crate) fn read_cancel(
        &mut self,
        stopping: impl FnMut(),
    ) -> Result<Result<CancelAnswer, String>, Unanswered> {
        cancel::read(&mut self.stdout, stopping)
    }

    pub(crate) fn read_follow(
        &mut self,
        follower: &mut Follower,
        mut show: impl FnMut(Output<'_>),
        progress: &mut dyn FnMut(),
    ) -> Result<Result<Finished, String>, Unanswered> {
        loop {
            if let ControlFlow::Break(answer) =
                follower.read(&mut self.stdout, &mut show, progress)?
            {
                return Ok(answer);
            }
        }
    }

    pub(crate) fn receive_copy(
        &mut self,
        id: &provider::RunTag,
        destination: &mut impl record::Destination,
        progress: &mut dyn FnMut(),
    ) -> Result<Result<record::Received, String>, Unanswered> {
        record::transfer(destination, progress, |held| {
            let ask = Ask::Copy(CopyRequest {
                id: id.as_str().to_owned(),
                held_bytes: held.len(),
            });
            self.sent(&ask, held)?;
            Ok(&mut self.stdout)
        })
    }

    fn sent(&mut self, ask: &Ask, body: &[u8]) -> Result<(), Unanswered> {
        let mut write = || -> io::Result<()> {
            if ask.buffered_bytes()? != body.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the request gives a different length for its body",
                ));
            }
            frame::write(&mut self.stdin, ask, &[])?;
            write_parts(&mut self.stdin, body)
        };
        write().map_err(|error| match error.kind() {
            io::ErrorKind::BrokenPipe => {
                Unanswered::Unreached("ended before the request".to_owned())
            }
            _ => Unanswered::Failed(format!("writing to `ssh` failed: {error}")),
        })
    }

    fn received<T: DeserializeOwned>(&mut self, what: &str) -> Result<T, Unanswered> {
        stream::head(&mut self.stdout, what)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // What it was asked is answered or given up on, and a `serve` still there ends with it.
        self.end();
    }
}

impl Link {
    /// Sends the group. Read one `put_answer` per input until its first failure.
    pub(crate) fn send_puts(
        &mut self,
        inputs: Vec<(&Missing, Box<dyn Read + '_>)>,
        mut progress: impl FnMut(u64),
    ) -> Result<(), Unanswered> {
        let put = |blob: &Missing| Put {
            digest: blob.digest.clone(),
            from: blob.held_bytes,
            size_bytes: blob.size_bytes,
        };
        let ask = match inputs.as_slice() {
            [] => return Ok(()),
            [(one, _)] => Ask::Put(put(one)),
            group => Ask::Puts {
                blobs: group.iter().map(|(blob, _)| put(blob)).collect(),
            },
        };
        let mut pipe = Pipe(&mut self.stdin);
        let failed = |error: io::Error| match error.kind() {
            io::ErrorKind::BrokenPipe => {
                Unanswered::Unreached("ended during the upload".to_owned())
            }
            _ => Unanswered::Failed(format!("writing to `ssh` failed: {error}")),
        };
        frame::write(&mut pipe, &ask, &[]).map_err(failed)?;
        for (blob, mut source) in inputs {
            let mut left = blob.size_bytes - blob.held_bytes;
            let capacity = usize::try_from(left)
                .unwrap_or(usize::MAX)
                .min(MAX_BODY_BYTES);
            let mut buffer = vec![0; capacity];
            while left > 0 {
                let size =
                    usize::try_from(left.min(MAX_BODY_BYTES as u64)).unwrap_or(MAX_BODY_BYTES);
                let part = &mut buffer[..size];
                source.read_exact(part).map_err(|error| Unanswered::Failed(format!(
                    "the file changed or could not be read while it was sent: {error}: send the task again"
                )))?;
                frame::write(&mut pipe, &Part, part).map_err(failed)?;
                left -= size as u64;
                progress(size as u64);
            }
        }
        Ok(())
    }

    pub(crate) fn put_answer(&mut self) -> Result<Result<PutAnswer, String>, Unanswered> {
        match self.received("the upload's answer")? {
            Head::Answered(answer) => Ok(Ok(answer)),
            Head::Refused { message } => Ok(Err(message)),
        }
    }
}

// A send has no deadline on its whole time. It stops once the connection takes no more bytes.
const STALL_TIMEOUT: Timespec = Timespec {
    tv_sec: 2 * 60,
    tv_nsec: 0,
};

struct Pipe<'a>(&'a mut ChildStdin);

impl Write for Pipe<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            let mut polled = [PollFd::new(&*self.0, PollFlags::OUT)];
            match event::poll(&mut polled, Some(&STALL_TIMEOUT)) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("it took no byte for {} s", STALL_TIMEOUT.tv_sec),
                    ));
                }
                Ok(_) => break,
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        // A writable pipe takes at least PIPE_BUF without waiting.
        self.0.write(&bytes[..bytes.len().min(libc::PIPE_BUF)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
