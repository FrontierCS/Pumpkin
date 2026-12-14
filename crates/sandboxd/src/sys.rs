//! The system calls the standard library doesn't offer, and the flags it doesn't name.
//!
//! Every errno a call returns is the world's, and returned: the kernel's security policy, a
//! security module's or a seccomp filter's, may fail any call with any errno.

use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};
use std::{io, mem, ptr};

use rustix::event::{EventfdFlags, eventfd};
use rustix::io::{Errno, retry_on_intr};
use rustix::process::{self, DumpableBehavior, Gid, Pid, Signal, Uid, WaitOptions};
use rustix::thread;
use sandboxd::driver::Child;
use schema::sandbox::ExitStatus;
use stdx::Context;

// A TLS relay thread may receive SIGCHLD even as the session shuts down.
// Keep the counter open for the process lifetime and close it on exec.
static WAKE: AtomicI32 = AtomicI32::new(-1);

#[expect(unsafe_code, reason = "neither std nor rustix provides sigaction")]
pub(crate) fn children() -> io::Result<&'static OwnedFd> {
    static CHILDREN: OnceLock<OwnedFd> = OnceLock::new();
    // Reap orphans adopted before we installed the handler, too.
    let fd = eventfd(1, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
    let counter = CHILDREN.get_or_init(|| fd);
    WAKE.store(counter.as_raw_fd(), Ordering::Release);
    // SAFETY: all fields are initialized before use. The handler has the
    // required ABI and accesses only the process-wide counter and errno.
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        let handler: extern "C" fn(libc::c_int) = notify;
        action.sa_sigaction = handler as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        if libc::sigaction(libc::SIGCHLD, &raw const action, ptr::null_mut()) == -1 {
            return Err(io::Error::last_os_error());
        }
        // The launcher may have blocked SIGCHLD. Leave it unblocked in
        // this thread and hence in the commands it starts.
        libc::sigaddset(&raw mut action.sa_mask, libc::SIGCHLD);
        let error = libc::pthread_sigmask(
            libc::SIG_UNBLOCK,
            &raw const action.sa_mask,
            ptr::null_mut(),
        );
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
    }
    Ok(counter)
}

#[expect(unsafe_code, reason = "the signal handler must save and restore errno")]
extern "C" fn notify(_: libc::c_int) {
    let fd = WAKE.load(Ordering::Acquire);
    let one = 1_u64;
    // SAFETY: write is async-signal-safe. The counter is nonblocking.
    // A full counter is already readable, so retry only on interruption.
    unsafe {
        let errno = libc::__errno_location();
        let saved = *errno;
        while libc::write(fd, (&raw const one).cast(), size_of::<u64>()) == -1
            && *errno == libc::EINTR
        {}
        *errno = saved;
    }
}

pub(crate) fn reap() -> io::Result<Child> {
    loop {
        let (pid, status) = match retry_on_intr(|| process::wait(WaitOptions::NOHANG)) {
            Ok(Some(reaped)) => reaped,
            Ok(None) => return Ok(Child::Running),
            Err(Errno::CHILD) => return Ok(Child::Empty),
            Err(error) => return Err(error.into()),
        };
        let status = if let Some(code) = status.exit_status() {
            ExitStatus::Code(code)
        } else if let Some(signal) = status.terminating_signal() {
            ExitStatus::Signal(signal)
        } else {
            // A child can make sandboxd its tracer. A stop consumes the
            // wait status but does not release the command's stream.
            assert!(status.stopped());
            continue;
        };
        return Ok(Child::Exited(pid.as_raw_pid(), status));
    }
}

/// A process forked while reading `/proc` can be missed, so freezing
/// repeats the scan as children exit.
pub(crate) fn kill_all_others() -> io::Result<()> {
    let own = process::getpid();
    let mut outcome = Ok(());
    for entry in fs::read_dir("/proc")? {
        // Each process is listed by its ID, among files of other names.
        let name = entry?.file_name();
        let pid = (name.to_str()).and_then(|name| name.parse().ok());
        let Some(pid) = pid.and_then(Pid::from_raw).filter(|&pid| pid != own) else {
            continue;
        };
        // One this process may not signal is skipped, as is one gone since `/proc` listed it.
        let killed = match process::kill_process(pid, Signal::KILL) {
            Ok(()) | Err(Errno::PERM | Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        };
        outcome = outcome.and(killed);
    }
    outcome
}

/// Has the kernel hand this process the orphans among its descendants, as it hands the first
/// process of a PID namespace every orphan in it: for a `sandboxd` whose platform puts a process
/// of its own first in each sandbox. Fails if the kernel refuses, as a security module's policy
/// may.
pub(crate) fn adopt_orphans() -> io::Result<()> {
    // Any process ID marks it on; the kernel reads only whether one is given.
    Ok(process::set_child_subreaper(Some(process::getpid()))?)
}

/// Whether the kernel hands this process the orphans of the processes it starts: as the first
/// process of its PID namespace, as `sandboxd` is in a sandbox that starts with it, or as one
/// that asked for them ([`adopt_orphans`]). Fails with prctl's errno.
pub(crate) fn gets_orphans() -> io::Result<bool> {
    if std::process::id() == 1 {
        return Ok(true);
    }
    Ok(process::child_subreaper()?.is_some())
}

/// Whether this process's effective user is root.
pub(crate) fn is_root() -> bool {
    process::geteuid().is_root()
}

/// Makes this process, started as root, `uid` and `gid` alone, for good: it sets
/// `no_new_privs`, so that no program it or its commands execute gains a privilege, a set-user-ID
/// one's included, then drops every supplementary group, then makes `gid` its real, effective
/// and saved group, then `uid` its user likewise, which takes every capability it had. Call it
/// before any thread starts: each call changes the calling thread alone. Fails with the errno of
/// the first call that fails.
pub(crate) fn become_user(uid: u32, gid: u32) -> io::Result<()> {
    let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
    thread::set_no_new_privs(true)?;
    thread::set_thread_groups(&[])?;
    thread::set_thread_res_gid(gid, gid, gid)?;
    thread::set_thread_res_uid(uid, uid, uid)?;
    Ok(())
}

/// Makes this process non-dumpable, so that the commands it starts, though they run as the
/// same user, can't reach it through `/proc`: the kernel then gives root the process's
/// `/proc/<pid>` entries, and lets only a process with `CAP_SYS_PTRACE` trace it, read its
/// memory, or open its files through `/proc/<pid>/fd`. That matters most for a container's
/// first process, whose standard output and error are the container's log, kept on the host:
/// a command that could open them could write there, outside the session.
///
/// The commands it starts don't inherit the flag, since `execve` resets it. Fails if the
/// kernel refuses, as a security module's policy may.
pub(crate) fn make_non_dumpable() -> io::Result<()> {
    Ok(process::set_dumpable_behavior(
        DumpableBehavior::NotDumpable,
    )?)
}

/// Opens the regular file at `path` with `options`, and fails for anything else there, a
/// symbolic link or a FIFO included. The file stays non-blocking, which Linux ignores for a
/// regular file, so a command may be handed it as its standard input, output or error.
pub(crate) fn open_regular(path: &Path, options: &mut OpenOptions) -> Result<File, String> {
    // The role's code, which runs as this user, can put anything at the paths `sandboxd` opens:
    // a link, such as to `/proc/self/fd/2`, which `make_non_dumpable` keeps from it; a FIFO,
    // which would block the open; or a terminal, which would become the controlling one.
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .context(path.display())?;
    if file.metadata().context(path.display())?.is_file() {
        Ok(file)
    } else {
        Err(format!(
            "{} is not a regular file: name one",
            path.display()
        ))
    }
}
