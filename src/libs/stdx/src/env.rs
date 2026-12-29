//! The process's environment, which `std` lets a process change only while it runs one thread.

use std::ffi::OsString;
use std::path::PathBuf;
use std::{env, fs, io};

/// The values of the environment variables `names`, each `None` where it is unset, which this
/// removes from the process's environment. No program that the process starts later inherits one.
///
/// # Panics
///
/// Panics if the process runs another thread: take the variables before it starts any.
#[expect(
    unsafe_code,
    clippy::disallowed_methods,
    reason = "`std` makes removing a variable `unsafe`, as another thread may read the environment \
              meanwhile"
)]
pub fn take<const N: usize>(names: [&str; N]) -> io::Result<[Option<OsString>; N]> {
    let threads = fs::read_dir("/proc/self/task")?.count();
    assert!(
        threads == 1,
        "the process runs {threads} threads while it takes variables from its environment: take \
         them before it starts another"
    );
    Ok(names.map(|name| {
        let value = env::var_os(name);
        // SAFETY: `remove_var` needs that no other thread reads or writes the environment
        // meanwhile. No other thread exists: the process ran one, this one, as its tasks show,
        // and only this thread could start another.
        unsafe { env::remove_var(name) };
        value
    }))
}

#[expect(
    clippy::disallowed_methods,
    reason = "POSIX defines HOME, and freedesktop.org's base directory specification XDG_CACHE_HOME"
)]
pub fn cache(what: &str) -> Result<PathBuf, String> {
    let dir = |variable| {
        let dir = env::var_os(variable).filter(|dir| !dir.is_empty());
        dir.map(PathBuf::from)
    };
    let cache = dir("XDG_CACHE_HOME").filter(|dir| dir.is_absolute());
    let cache = cache.or_else(|| Some(dir("HOME")?.join(".cache")));
    let cache =
        cache.ok_or("HOME is unset or empty: set it, or set XDG_CACHE_HOME to an absolute path")?;
    Ok(cache.join("pumpkin").join(what))
}
