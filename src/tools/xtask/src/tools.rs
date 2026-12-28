//! Pinned tools for Linux on x86-64, each downloaded on first use.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use crate::{Result, read, run};

#[derive(Clone, Copy)]
pub struct Tool {
    url: &'static str,
    sha256: &'static str,
    /// Where the archive holds the program. A download that is no archive is the program.
    program: &'static str,
}

pub const BUILDIFIER: Tool = Tool {
    url: "https://github.com/bazel-contrib/buildtools/releases/download/v10.2.0/buildifier-linux-amd64",
    sha256: "470844069d710d0b7740e55007071c63e4d00be89a833dce5d1a91790e84dc28",
    program: "buildifier-linux-amd64",
};

pub const NEXTEST: Tool = Tool {
    url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.151/cargo-nextest-0.9.151-x86_64-unknown-linux-musl.tar.gz",
    sha256: "6b284d6fde9670dfb6ee10ea9d9abbc85f95643d3f592472d420d82e257b3a6c",
    program: "cargo-nextest",
};

pub const NODE: Tool = Tool {
    url: "https://nodejs.org/dist/v24.22.3/node-v24.22.3-linux-x64.tar.xz",
    sha256: "4f2b175a6d53a5c617a80dba2676238a0688cef28c6da4eba35c7d844e66fcfb",
    program: "node-v24.22.3-linux-x64/bin/node",
};

pub const PRETTIER: Tool = Tool {
    url: "https://registry.npmjs.org/prettier/-/prettier-3.10.1.tgz",
    sha256: "8625d008f4f0d7d513509ecc269b4b2a551a6f1ea3a57ac880e13e84a434213c",
    program: "package/bin/prettier.cjs",
};

pub const TSC: Tool = Tool {
    url: "https://github.com/microsoft/TypeScript/releases/download/v7.0.2/typescript-linux-x64.tgz",
    sha256: "7ecad6f67377e831856367ab062ef394f21506a611405bf8ac0ff039348637d3",
    program: "package/lib/tsc",
};

pub const ZIG: Tool = Tool {
    url: "https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz",
    sha256: "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
    program: "zig-x86_64-linux-0.16.0/zig",
};

/// The path of `tool`'s program, in a cache that every checkout shares.
pub fn fetched(tool: Tool) -> Result<PathBuf> {
    let Tool {
        url,
        sha256,
        program,
    } = tool;
    let home = env::home_dir().ok_or("no home directory is set: set HOME")?;
    let cache = home.join(".cache/pumpkin/tools");
    let entry = cache.join(sha256);
    let path = entry.join(program);
    if path.exists() {
        return Ok(path);
    }
    fs::create_dir_all(&cache)?;
    // Aside, as another checkout may fetch it at the same time.
    let aside = tempfile::tempdir_in(&cache)?;
    let download = aside.path().join("download");
    let mut curl = Command::new("curl");
    curl.args(["--location", "--fail", "--silent", "--show-error"]);
    run(curl.arg("--output").arg(&download).arg(url))?;
    let found = self::sha256(&download)?;
    if found != sha256 {
        return Err(format!("{url} has the SHA-256 {found}, not {sha256}").into());
    }
    let unpacked = aside.path().join("unpacked");
    fs::create_dir(&unpacked)?;
    if url.ends_with(program) {
        fs::rename(&download, unpacked.join(program))?;
    } else {
        let mut tar = Command::new("tar");
        tar.arg("--extract").arg("--file").arg(&download);
        run(tar.arg("--directory").arg(&unpacked))?;
    }
    match fs::rename(&unpacked, &entry) {
        Err(error) if !path.exists() => Err(error.into()),
        _ => Ok(path),
    }
}

pub fn sha256(file: &Path) -> Result<String> {
    let printed = read(Command::new("sha256sum").arg(file))?;
    let (sha256, _) = printed.split_once(' ').unwrap_or_default();
    Ok(sha256.to_owned())
}
