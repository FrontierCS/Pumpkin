//! The workflow IR and the sandbox wire protocol. Keep dependencies small because
//! `sandboxd` links this crate into every sandbox.

mod decoder;
mod env;
pub mod frame;
pub mod ir;
pub mod sandbox;
pub mod words;
pub mod workflow;

// Paths are normalized. A prefix must end at a component boundary so that
// /opt/a contains /opt/a/b but excludes /opt/ab.
fn path_holds(dir: &str, path: &str) -> bool {
    let below = path.strip_prefix(dir.trim_end_matches('/'));
    below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    (bytes.iter())
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .map(|nibble| char::from(DIGITS[usize::from(nibble)]))
        .collect()
}
