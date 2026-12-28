//! Builds the executables that Pumpkin embeds and installs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use stdx::{Context as _, whole};

use crate::tools::{BUILDIFIER, ZIG, fetched};
use crate::{Result, cargo, ci, read, run, target};

pub const TARGET_TRIPLE: &str = "x86_64-unknown-linux-musl";

#[derive(Clone, Copy)]
pub enum Embed {
    Debug,
    Release,
}

/// Builds the files that `pumpkin` embeds, and puts them where its build script reads them.
pub fn embed(how: Embed) -> Result<()> {
    let packages = ["sandboxd", "ec2-boot"];
    let (built, profiles) = match how {
        Embed::Debug => {
            // In the whole workspace, whose features the tests build them with too.
            let mut build = cargo(&["build", "--locked"]);
            build.args(ci::ALL);
            run(build.args(packages.iter().flat_map(|name| ["--bin", name])))?;
            (target()?.join("debug"), &["debug"][..])
        }
        Embed::Release => {
            for package in packages {
                release(package)?;
            }
            (released()?, &["debug", "release"][..])
        }
    };
    // Without its debug information, which would add megabytes to the download of a release.
    let buildifier = target()?.join("buildifier");
    let mut strip = Command::new("strip");
    strip
        .args(["--strip-debug", "--output-file"])
        .arg(&buildifier);
    run(strip.arg(fetched(BUILDIFIER)?))?;
    let mut files = vec![("buildifier", buildifier)];
    files.extend(packages.map(|name| (name, built.join(name))));
    for profile in profiles {
        let dir = Path::new(env!("PUMPKIN_EMBEDDED")).join(profile);
        fs::create_dir_all(&dir)?;
        for (name, from) in &files {
            // One that holds the same keeps its time, so Cargo has nothing to rebuild.
            let bytes = fs::read(from).context(from.display())?;
            whole::converge(&dir.join(name), &bytes, 0o755)?;
        }
    }
    Ok(())
}

/// Builds Pumpkin as a release has it into `dir`/bin.
pub fn install(dir: &Path) -> Result<()> {
    embed(Embed::Release)?;
    release("pumpkin")?;
    let bin = dir.join("bin");
    fs::create_dir_all(&bin)?;
    let (pumpkin, admin) = (bin.join("pumpkin"), bin.join("pumpkin-admin"));
    // Replaced, as a running one can't be written to.
    whole::converge(&pumpkin, &fs::read(released()?.join("pumpkin"))?, 0o755)?;
    if admin.exists() {
        fs::remove_file(&admin)?;
    }
    Ok(fs::hard_link(&pumpkin, &admin)?)
}

fn released() -> Result<PathBuf> {
    Ok(target()?.join(TARGET_TRIPLE).join("release"))
}

/// Builds the executable of `package` that a release has: optimized, naming its commit, and
/// linked statically with musl.
fn release(package: &str) -> Result<()> {
    // Zig brings musl's headers, which C code needs. It takes its last `--target`, and can't read
    // the one that `cc` gives.
    let zig = fetched(ZIG)?;
    let cc = target()?.join("zig-cc");
    let script = format!(
        "#!/bin/sh\nexec '{}' cc \"$@\" --target=x86_64-linux-musl -fno-sanitize=all\n",
        zig.display()
    );
    whole::converge(&cc, script.as_bytes(), 0o755)?;
    let mut git = Command::new("git");
    git.args(["log", "--max-count=1", "--date=short", "--format=%H %cd"]);
    let mut build = cargo(&["build", "--release", "--locked", "--target", TARGET_TRIPLE]);
    build
        .args(["--package", package])
        // In place of this machine's flags, such as `target-cpu=native`, whose build crashes on
        // an older CPU.
        .env("CARGO_ENCODED_RUSTFLAGS", "")
        .env("CC_x86_64_unknown_linux_musl", &cc)
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .env("PUMPKIN_COMMIT", read(&mut git)?);
    run(&mut build)
}
