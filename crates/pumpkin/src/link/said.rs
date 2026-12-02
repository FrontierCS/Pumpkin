//! What a link's `ssh` writes to its standard error, read as it comes, and kept for the message
//! of a link that gives no answer.

use std::io::{self, Read as _};
use std::process::{ChildStderr, ExitStatus};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use stdx::unpoisoned;

// The most of a link's standard error that is kept: enough for a clap usage error or a panic's
// message. Kubernetes bounds a response's warnings at 4 Ki runes:
// https://github.com/kubernetes/kubernetes/blob/ab69524f795c42094a6630298ff53f3c3ebab7f4/staging/src/k8s.io/apiserver/pkg/endpoints/filters/warning.go#L39-L42
const SAID_TAIL_BYTES: usize = 4096;

// How long a link that gave no answer waits for its standard error to end. An `ssh` that ended
// closes it at once, unless a process that it started still holds it. Go's test runner gives a
// test's streams as long:
// https://github.com/golang/go/blob/46b62495e1bf4d56e0313320772ae588d9119aed/src/cmd/go/internal/test/test.go#L848
const SAID_WAIT: Duration = Duration::from_secs(5);

/// Whether `status` is the 255 that `ssh` exits with for an error of its own.
pub(crate) fn ssh_failed(status: ExitStatus) -> bool {
    status.code() == Some(255)
}

/// The end of what a link's `ssh` wrote to its standard error, which the command there writes to
/// as well.
#[derive(Default)]
pub(crate) struct Said {
    /// Its last [`SAID_TAIL_BYTES`] at most.
    pub(crate) tail: Vec<u8>,
    /// Whether it wrote more before `tail`.
    pub(crate) cut: bool,
    /// Whether the `ssh` ended with an error of its own, which its last line then says, rather
    /// than with the command's status.
    pub(crate) ssh_failed: bool,
}

impl Said {
    /// Of an `ssh` that ended with `status`, having written `stderr`.
    pub(crate) fn whole(mut stderr: Vec<u8>, status: ExitStatus) -> Self {
        let cut = stderr.len() > SAID_TAIL_BYTES;
        stderr.drain(..stderr.len().saturating_sub(SAID_TAIL_BYTES));
        Self {
            tail: stderr,
            cut,
            ssh_failed: ssh_failed(status),
        }
    }
}

#[derive(Default)]
pub(super) struct Saying {
    // What was read so far, and whether the stream has ended.
    read: Mutex<(Said, bool)>,
    ended: Condvar,
}

impl Saying {
    /// What was read, once the stream has ended, or after [`SAID_WAIT`] if `awaited` and it
    /// hasn't.
    pub(super) fn taken(&self, awaited: bool) -> Said {
        let wait = if awaited { SAID_WAIT } else { Duration::ZERO };
        let read = unpoisoned(self.read.lock());
        let waited = (self.ended).wait_timeout_while(read, wait, |read| !read.1);
        std::mem::take(&mut unpoisoned(waited).0.0)
    }

    // Reads `stderr` to its end, so that the `ssh` never waits to write to it.
    pub(super) fn keep(&self, mut stderr: ChildStderr) {
        let mut chunk = [0; SAID_TAIL_BYTES];
        loop {
            let read = stderr.read(&mut chunk);
            let mut kept = unpoisoned(self.read.lock());
            match read {
                Ok(bytes @ 1..) => {
                    let said = &mut kept.0;
                    said.tail.extend_from_slice(&chunk[..bytes]);
                    let over = said.tail.len().saturating_sub(SAID_TAIL_BYTES);
                    said.tail.drain(..over);
                    said.cut |= over > 0;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => {
                    kept.1 = true;
                    self.ended.notify_all();
                    return;
                }
            }
        }
    }
}
