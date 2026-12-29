#![expect(
    unsafe_code,
    clippy::disallowed_methods,
    reason = "nextest runs each test in its own process"
)]

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

static ENV_LOCK: Mutex<()> = Mutex::new(());

pub struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    pub fn set_all(vars: Vec<(&'static str, OsString)>) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut saved = Vec::with_capacity(vars.len());
        for (key, val) in vars {
            saved.push((key, env::var_os(key)));
            // SAFETY: serialized by ENV_LOCK before spawning background threads.
            unsafe { env::set_var(key, val) };
        }
        Self { saved, _lock: lock }
    }
    pub fn prepend_path(dir: &Path) -> Self {
        Self::set_all(vec![("PATH", Self::prepended_path(dir))])
    }
    pub fn prepended_path(dir: &Path) -> OsString {
        let mut ps = vec![dir.to_path_buf()];
        if let Some(p) = env::var_os("PATH") {
            ps.extend(env::split_paths(&p));
        }
        env::join_paths(ps).unwrap()
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: serialized by ENV_LOCK after joining background threads.
        unsafe {
            for (key, prev) in self.saved.iter().rev() {
                if let Some(v) = prev {
                    env::set_var(key, v);
                } else {
                    env::remove_var(key);
                }
            }
        }
    }
}
