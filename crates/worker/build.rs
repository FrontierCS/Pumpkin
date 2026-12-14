use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

#[expect(
    clippy::disallowed_methods,
    reason = "Cargo runs the same crate for a different target, including on non-Unix build hosts"
)]
fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_ARCH")? == "wasm32" {
        // The deepest language fixture exercises the guest stack independently of the host's.
        const STACK_BYTES: usize = 2 << 20;
        // Leave room for small bodies so their first allocation needn't
        // grow linear memory and copy the entire guest stack.
        const HEAP_BYTES: usize = 256 << 10;
        println!("cargo::rustc-link-arg=-zstack-size={STACK_BYTES}");
        println!("cargo::rustc-link-arg=--initial-heap={HEAP_BYTES}");
        return Ok(());
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for name in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
    ] {
        println!("cargo::rerun-if-changed={}", root.join(name).display());
    }
    for package in ["worker", "schema", "recipe", "lang"] {
        let dir = root.join("crates").join(package);
        for name in ["src", "Cargo.toml"] {
            println!("cargo::rerun-if-changed={}", dir.join(name).display());
        }
    }
    // Keep the guest build out of the enclosing Cargo's locked target directory.
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    let target = out.join("guest");
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let remaps = flags
        .split('\x1f')
        .filter(|flag| flag.starts_with("--remap-path-prefix="))
        .collect::<Vec<_>>()
        .join("\x1f");
    let status = Command::new(env::var_os("CARGO").ok_or("Cargo did not set CARGO")?)
        .current_dir(root)
        .args([
            "rustc",
            "--frozen",
            "--release",
            "--lib",
            "--package",
            "worker",
            "--crate-type",
            "cdylib",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        // Keep this module small independently of the host's build profile.
        .env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "s")
        .env("CARGO_PROFILE_RELEASE_LTO", "fat")
        .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1")
        .env("CARGO_PROFILE_RELEASE_STRIP", "symbols")
        .env("CARGO_ENCODED_RUSTFLAGS", remaps)
        .env_remove("RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .status()?;
    if !status.success() {
        return Err(format!("building the workflow worker failed ({status})").into());
    }
    fs::copy(
        target.join("wasm32-unknown-unknown/release/worker.wasm"),
        out.join("worker.wasm"),
    )?;
    Ok(())
}
