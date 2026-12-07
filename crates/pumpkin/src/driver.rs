//! The driver, the process that drives a run, and how `pumpkin run` starts it and learns that
//! the run has started.
//!
//! `run` starts the driver by executing itself as `pumpkin driver`, a hidden command, in the
//! process group `run` is in, and the driver first asks the kernel to send it SIGTERM if `run`
//! ends ([`die_with_run`]). While `run` waits for the driver to start the run, `run` catches
//! SIGINT, SIGTERM and SIGHUP, forwards the signal to the driver, and waits for the driver to
//! cancel any active build process groups and exit before `run` exits. The driver reads the
//! configuration and the upstream's key itself: the key never crosses argv, the environment or
//! the pipe.
//!
//! The driver's arguments are `run`'s process ID, the run's id, which `run` mints
//! ([`runtime::new_id`]), who reads what it says ([`crate::Reader`]), and, after `--`, `run`'s
//! own: the driver also builds the task's images. Its standard output is a pipe
//! to `run`, which carries at most two lines: the run's id once its record is locked
//! ([`locked`]), then [`STARTED`] once the run has started ([`announce`]). Before the second,
//! the driver withdraws the kernel's signal and leaves `run`'s session, so no signal aimed at
//! `run` reaches a run that `run` says has started.

use std::env;
use std::ffi::{CStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, PipeReader, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};

use provider::RunTag;
use runtime::Record;
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, set_parent_process_death_signal};
use rustix::stdio::{dup2_stderr, dup2_stdout};
use stdx::Context;
use stdx::process::Environment;

mod used;

pub(crate) use used::used;

/// The name that the driver gives its process, as `ps` and `pgrep` show it.
pub(crate) const NAME: &CStr = c"pumpkin-driver";

const STARTED: &str = "started";

/// A driver that `run` has started, and not yet heard from.
pub(crate) struct Driver {
    child: Child,
    pipe: PipeReader,
    buf: Vec<u8>,
}

pub(crate) enum Handoff {
    Started(Record),
    /// The driver ended, with this status, before the run started, and after it made this
    /// record, if it made one.
    Ended(ExitStatus, Option<Record>),
}

impl Driver {
    /// Starts the driver of the run `id`, which takes this process's ID, `id` and `reader`, then
    /// parses `args` as `pumpkin run`'s.
    pub(crate) fn spawn(
        id: &RunTag,
        reader: crate::Reader,
        args: &[OsString],
    ) -> Result<Self, String> {
        let (pipe, output) = io::pipe().context("making the driver's pipe failed")?;
        // `pumpkin` itself, even if its file is replaced meanwhile.
        let mut command = stdx::process::command("/proc/self/exe", Environment::Inherited);
        // An emulator that binfmt_misc starts without its `P` flag gets the executable's path as
        // `argv[0]`. Lima registers Rosetta so. The kernel passes the other arguments on as they
        // are, so the command is the first argument, as OpenJDK gives `jspawnhelper` its mode:
        // https://github.com/openjdk/jdk/commit/47d00a4cbeff5d757dda9c660dfd2385c02a57d7
        // `argv[0]` is this process's own, as runc gives its `init`, so `ps -f` shows the driver as
        // `pumpkin driver …` rather than as `/proc/self/exe driver …`:
        // https://github.com/opencontainers/runc/blob/48dfb3a2c0bc9967074e04609493a500120ba018/libcontainer/container_linux.go#L530-L537
        if let Some(argv0) = env::args_os().next() {
            command.arg0(argv0);
        }
        command
            .arg("driver")
            .arg(std::process::id().to_string())
            .arg(id.as_str())
            .arg(reader.word())
            .arg("--")
            .args(args);
        let child =
            stdx::process::spawn(&mut command, Stdio::null(), output.into(), Stdio::inherit());
        let child = child.context("starting the driver failed")?;
        // The command holds the pipe's write end, which must close here for its read to end
        // once the driver has closed its own.
        drop(command);
        Ok(Self {
            child,
            pipe,
            buf: Vec::new(),
        })
    }

    /// Waits until the driver has started the run, whose record it makes in `runs`, or ended.
    ///
    /// Catches SIGINT, SIGTERM and SIGHUP while waiting so `run` forwards them to the driver and
    /// waits for the driver to terminate its build process groups cleanly before exiting, then
    /// restores the previous signal actions before returning.
    pub(crate) fn started(mut self, runs: &Path) -> Result<Handoff, String> {
        let _signals = stdx::signal::catch_scoped(&[Signal::INT, Signal::TERM, Signal::HUP])
            .context("setting the handlers of SIGINT, SIGTERM and SIGHUP failed")?;
        let mut forwarded = None;
        let id = self.line(&mut forwarded)?;
        if let Some(id) = &id
            && self.line(&mut forwarded)?.as_deref() == Some(STARTED)
        {
            return Ok(Handoff::Started(Record::open(&runs.join(id))?));
        }
        let status = self.child.wait().context("waiting for the driver failed")?;
        let record = id.map(|id| Record::open(&runs.join(id))).transpose()?;
        Ok(Handoff::Ended(status, record))
    }

    /// The next line from the driver, if it sent one before it closed the pipe.
    fn line(&mut self, forwarded: &mut Option<Signal>) -> Result<Option<String>, String> {
        loop {
            if let Some(newline) = self.buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8(self.buf[..newline].to_vec())
                    .map_err(|error| format!("reading from the driver failed: {error}"))?;
                self.buf.drain(..=newline);
                return Ok(Some(line));
            }
            if forwarded.is_none()
                && let Some(signal) = stdx::signal::caught()
            {
                // If the driver already wrote its handoff line before the signal arrived, read it
                // rather than signalling an already-detached driver.
                let ready = self.poll_pipe(Some(&Timespec::default()))?;
                if !ready {
                    *forwarded = Some(signal);
                    self.forward_signal(signal);
                }
            }
            if !self.poll_pipe(None)? {
                continue;
            }
            let mut chunk = [0_u8; 256];
            match self.pipe.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(format!("reading from the driver failed: {error}")),
            }
        }
    }

    /// Waits on the driver pipe, returning `true` when readable or closed and `false` on `EINTR`
    /// or a non-blocking poll with no events.
    fn poll_pipe(&self, timeout: Option<&Timespec>) -> Result<bool, String> {
        let mut fds = [PollFd::new(&self.pipe, PollFlags::IN)];
        match rustix::event::poll(&mut fds, timeout) {
            Ok(0) | Err(Errno::INTR) => Ok(false),
            Ok(_) => Ok(fds[0]
                .revents()
                .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)),
            Err(error) => Err(format!(
                "waiting for the driver failed: {}",
                io::Error::from(error)
            )),
        }
    }

    fn forward_signal(&self, signal: Signal) {
        if let Some(pid) = Pid::from_raw(self.child.id().cast_signed()) {
            let _ = kill_process(pid, signal);
        }
    }
}

/// Asks the kernel to send SIGTERM to the driver when `run`, whose process ID is `run_pid`,
/// ends, until [`announce`] withdraws that. `run` spawns the driver from its main thread, which
/// lasts as long as `run` does. Fails if `run` has ended already.
pub(crate) fn die_with_run(run_pid: u32) -> Result<(), String> {
    // SIGTERM (not SIGKILL) lets the driver catch parent death, cancel active build process
    // groups cleanly, and remove scratch directories even if `run` is killed abruptly.
    let asked = set_parent_process_death_signal(Some(Signal::TERM));
    asked.context("asking the kernel to end the driver with `run` failed")?;
    // If `run` ended before the kernel was asked, the signal is not coming.
    if std::os::unix::process::parent_id() != run_pid {
        return Err("`run` ended before its driver asked to end with it".to_owned());
    }
    Ok(())
}

/// Tells `run` the id of the run whose record the driver has locked.
pub(crate) fn locked(id: &str) -> Result<(), String> {
    send(id).context("telling `run` the run's id failed")
}

/// Makes the driver outlive `run`, now that the run whose record is `record` has started, tells
/// `run` so, and points the driver's standard output and error at the record's `driver.log`.
/// Fails before `run` is told if `driver.log` can't be opened, the kernel's signal withdrawn or
/// `run`'s session left, and after it if the output can't be pointed at `driver.log`.
pub(crate) fn announce(record: &Path) -> Result<(), String> {
    let path = record.join("driver.log");
    let log = OpenOptions::new().append(true).open(&path);
    let log = log.context(path.display())?;
    let outliving = set_parent_process_death_signal(None);
    outliving.context("asking the kernel to let the driver outlive `run` failed")?;
    // From here to the new session, a signal to `run` alone leaves the run going, unannounced,
    // and one to `run`'s process group ends `run` and interrupts the run before `run` hears of
    // the start: neither has `run` say that a run started which a signal then ends.
    rustix::process::setsid().context("leaving `run`'s session failed")?;
    // A `run` that can't be told has ended, so the run goes on unannounced, as its id was said
    // when the record was locked.
    let _ = send(STARTED);
    // Pointing the standard output elsewhere closes the pipe, so `run` hears no more.
    let redirected = dup2_stdout(&log).and_then(|()| dup2_stderr(&log));
    redirected.context(path.display())
}

/// Sends `line` and its newline to `run`, in one `write`.
fn send(line: &str) -> io::Result<()> {
    crate::print(format!("{line}\n").as_bytes())
}
