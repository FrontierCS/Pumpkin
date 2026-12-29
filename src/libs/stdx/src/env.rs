use std::env;
use std::path::PathBuf;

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
