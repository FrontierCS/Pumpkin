//! Makes the files of a release: the launcher that a team commits, the pin that names the
//! archive, and the archive.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::binaries::TARGET_TRIPLE;
use crate::tools::sha256;
use crate::{Result, binaries, read, run};

pub fn make(tag: &str) -> Result<()> {
    let assets = Path::new("target/release-assets").join(tag);
    fs::create_dir_all(&assets)?;
    let scratch = tempfile::tempdir_in("target")?;
    let dist = scratch.path().join("dist");
    binaries::install(&dist)?;
    let commit = read(Command::new("git").args(["rev-parse", "HEAD"]))?;
    fs::write(dist.join("commit"), format!("{commit}\n"))?;
    fs::copy(
        "src/tools/xtask/src/release/buildifier-LICENSE",
        dist.join("buildifier-LICENSE"),
    )?;
    // `pumpkin docs` and `pumpkin examples` read the guides, which link `deploy`.
    let guides = scratch.path().join("guides.tar");
    let mut git = Command::new("git");
    git.args(["archive", "--output"]).arg(&guides);
    git.args(["HEAD", "README.md", "deploy", "docs"]);
    git.arg(":(exclude)docs/dev");
    run(&mut git)?;
    run(&mut extract(&guides, &dist))?;

    let name = format!("pumpkin-{tag}-{TARGET_TRIPLE}.tar.xz");
    let archive = assets.join(&name);
    let mut tar = Command::new("tar");
    tar.args(["--create", "--xz", "--file"]).arg(&archive);
    // Readable by everyone, whatever the umask here, as root may unpack it for others.
    tar.args(["--mode=u=rwX,go=rX", "--owner=0", "--group=0"]);
    tar.arg("--directory").arg(&dist);
    tar.args(["bin", "buildifier-LICENSE", "commit"]);
    run(tar.args(["README.md", "deploy", "docs"]))?;

    let unpacked = scratch.path().join("unpacked");
    fs::create_dir(&unpacked)?;
    run(&mut extract(&archive, &unpacked))?;
    try_out(&unpacked)?;

    fs::copy(
        "src/tools/xtask/src/release/pumpkin",
        assets.join("pumpkin"),
    )?;
    let url = format!("https://github.com/FrontierCS/Pumpkin/releases/download/{tag}/{name}");
    let pin = format!("{url} {}\n", sha256(&archive)?);
    fs::write(assets.join("pumpkinversion"), pin)?;
    Ok(())
}

/// Runs what a user of the release first runs.
fn try_out(release: &Path) -> Result<()> {
    let bin = fs::canonicalize(release.join("bin"))?;
    let pumpkin = |args: &[&str]| {
        let mut pumpkin = Command::new(bin.join("pumpkin"));
        pumpkin
            .args(args)
            .env("XDG_CACHE_HOME", release.join("cache"));
        pumpkin
    };
    run(Command::new(bin.join("pumpkin-admin")).arg("--version"))?;
    run(&mut pumpkin(&["--version"]))?;
    let hello = read(&mut pumpkin(&["examples", "--path", "hello"]))?;
    let config = read(&mut pumpkin(&["examples", "--path", "containerd.toml"]))?;
    run(&mut pumpkin(&["check", &hello, "--config", &config]))
}

fn extract(archive: &Path, to: &Path) -> Command {
    let mut tar = Command::new("tar");
    tar.arg("--extract").arg("--file").arg(archive);
    tar.arg("--directory").arg(to);
    tar
}
