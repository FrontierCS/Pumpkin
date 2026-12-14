//! Names the commit that Pumpkin is built from, for `runtime::BUILD`: its hash and its date, as
//! git gives them, in `PUMPKIN_COMMIT_HASH` and `PUMPKIN_COMMIT_DATE`, set on every build, and
//! both empty outside a git checkout of Pumpkin's repository, or if git can't say.

#[cfg(all(target_os = "linux", feature = "live"))]
#[path = "build/metadata.rs"]
mod metadata;

fn main() {
    let commit = commit();
    let (hash, date) = commit
        .as_deref()
        .and_then(|line| line.split_once(' '))
        .unwrap_or_default();
    // Never inherit these from Cargo's environment, even when git can't say.
    println!("cargo::rustc-env=PUMPKIN_COMMIT_HASH={hash}");
    println!("cargo::rustc-env=PUMPKIN_COMMIT_DATE={date}");
}

fn commit() -> Option<String> {
    #[cfg(all(target_os = "linux", feature = "live"))]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        return metadata::commit();
    }
    None
}
