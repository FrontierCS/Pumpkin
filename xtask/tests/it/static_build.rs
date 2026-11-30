//! What a static build refuses before building: a Rust toolchain other than the pinned downloads.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Output;

use stdx::process::{self, Environment};
use test_support::TestDir;

/// Runs `cargo xtask build` into `scratch`, with `bin` before the caller's PATH.
fn build(scratch: &Path, cargo_home: &Path, bin: &Path) -> Output {
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    process::command(
        env!("CARGO_BIN_EXE_xtask"),
        Environment::Only(&["HOME", "RUSTUP_HOME", "XDG_CACHE_HOME"]),
    )
    .args(["build", "--root"])
    .arg(scratch.join("root"))
    .env("PATH", path)
    .env("CARGO_HOME", cargo_home)
    .output()
    .unwrap()
}

/// Asserts that `output` failed and that its error names each of `parts`.
fn refused(output: &Output, parts: &[&str]) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    for part in parts {
        assert!(error.contains(part), "{part}\n{error}");
    }
}

#[test]
fn refuses_a_rustc_other_than_the_pinned_downloads() {
    let scratch = TestDir::new();
    let home = scratch.path().join("cargo");
    let bin = scratch.path().join("bin");
    let sysroot = scratch.path().join("sysroot");
    for dir in [&home, &bin, &sysroot.join("lib/rustlib")] {
        fs::create_dir_all(dir).unwrap();
    }
    // A rustc that names the pinned release, as a distribution's build of it would.
    let rustc = bin.join("rustc");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$*\" = '--print sysroot' ]; then echo {}; exit; fi\n\
         printf 'rustc 1.99.1 (58cf8f9c3 2026-10-13)\\nbinary: rustc\\n\
         commit-hash: 58cf8f9c35b355199727627d07ae34a4e2846d67\\nrelease: 1.99.1\\n'\n",
        sysroot.display()
    );
    fs::write(&rustc, script).unwrap();
    fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();

    let output = build(scratch.path(), &home, &bin);
    refused(
        &output,
        &[
            "multirust-channel-manifest.toml failed",
            "put rustup's cargo and rustc first on PATH",
        ],
    );

    // A manifest from another build of the same version.
    let manifest = "[pkg.rustc]\nversion = \"1.99.1 (58cf8f9c3 2026-10-13)\"\n\n\
                    [pkg.rustc.target.x86_64-unknown-linux-gnu]\nxz_hash = \"00\"\n";
    fs::write(
        sysroot.join("lib/rustlib/multirust-channel-manifest.toml"),
        manifest,
    )
    .unwrap();
    let output = build(scratch.path(), &home, &bin);
    refused(
        &output,
        &[
            "cargo for x86_64-unknown-linux-gnu",
            "rust-std for x86_64-unknown-linux-musl",
            "rustc for x86_64-unknown-linux-gnu",
            "update the pins with rust-toolchain.toml",
        ],
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!error.contains("the running rustc"), "{error}");
}
