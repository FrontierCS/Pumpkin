//! A release ships a launcher, its one-line pin and the static archive named by the pin.
//! Publication checks all three against the tag before attaching them to a draft.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::Path;
use std::process::Command;

use stdx::Context as _;
use stdx::process::{self, Bound, Echo, Environment, Run};

use crate::repo::{Repo, STEP_TIMEOUT};
use crate::{BUILD_TIMEOUT, MUSL, Result, build, ran, read, root, step, tools};

struct Release<'a> {
    tag: &'a str,
    commit: String,
    archive: String,
    launcher: Vec<u8>,
}

impl Release<'_> {
    fn pin(&self, dir: &Path) -> Result<String> {
        let digest = tools::sha256(&read_file(&dir.join(&self.archive))?);
        Ok(format!("{} {} {digest}\n", self.tag, self.commit))
    }
}

pub(super) fn run(tag: &str, publish: bool, reproduce: bool) -> Result<()> {
    if !tag.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(format!(
            "unsupported release tag {tag:?}: use letters, digits, dots, underscores and hyphens, \
             starting with a letter or digit"
        )
        .into());
    }

    let repo = Repo { root: root() };
    let revision = if publish {
        format!("refs/tags/{tag}^{{commit}}")
    } else {
        "HEAD".to_owned()
    };
    let commit = repo.git(["rev-parse", "--verify", &revision])?;
    let mut show = repo.command(["show", &format!("{commit}:dist/pumpkin")]);
    let launcher = captured(&mut show)?;
    let release = Release {
        tag,
        commit,
        archive: archive_name(tag),
        launcher,
    };

    let output = root().join("target/release-assets").join(tag);
    if publish {
        if reproduce {
            return Err(
                "`--reproduce` builds the release, and `--publish` only publishes it".into(),
            );
        }
        return publish_assets(&output, &release);
    }

    fs::create_dir_all(&output).context(format_args!("making {} failed", output.display()))?;
    // Stage on the output filesystem so each checked artifact can replace its predecessor.
    let staging = tempfile::Builder::new()
        .prefix(".build.")
        .tempdir_in(&output);
    let staging = staging.context(format_args!(
        "making a directory in {} failed",
        output.display()
    ))?;
    let built = package(staging.path(), &output, &release);
    let cleaned = staging
        .close()
        .context("removing the staging directory failed");
    built?;
    cleaned?;
    if reproduce {
        reproduced(&release, &output)?;
    }
    Ok(())
}

fn archive_name(tag: &str) -> String {
    format!("pumpkin-{tag}-{MUSL}.tar.xz")
}

/// Builds the release again in a fresh target directory, under another tag, with environment
/// variables and a Cargo home config that would change the binaries if they reached the build. The
/// archive holds no tag, so both builds must give the same bytes.
fn reproduced(release: &Release<'_>, output: &Path) -> Result<()> {
    let target = tempfile::Builder::new()
        .prefix(".rebuild.")
        .tempdir_in(root().join("target"))
        .context("making a target directory for the rebuild failed")?;
    let tag = format!("{}.rebuild", release.tag);
    let home = target.path().join("caller-cargo-home");
    fs::create_dir(&home).context(format_args!("making {} failed", home.display()))?;
    let registry = tools::cargo_home()?.join("registry");
    symlink(&registry, home.join("registry")).context("linking the crate downloads failed")?;
    let config = "[profile.release]\nopt-level = 0\n\n[build]\nrustflags = [\"-Copt-level=0\"]\n";
    write(&home.join("config.toml"), config)?;
    let xtask = env::current_exe().context("finding xtask's own executable failed")?;
    let mut rebuild = process::command(xtask, Environment::Inherited);
    rebuild
        .args(["release", &tag])
        .env("CARGO_TARGET_DIR", target.path())
        .env("CARGO_HOME", &home)
        .env("CFLAGS", "-O0")
        .env("RUSTFLAGS", "-Copt-level=0")
        .env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "0");
    ran(&mut rebuild, step(BUILD_TIMEOUT))?;
    let assets = root().join("target/release-assets").join(&tag);
    let first = tools::sha256(&read_file(&output.join(&release.archive))?);
    let second = tools::sha256(&read_file(&assets.join(archive_name(&tag)))?);
    if first != second {
        return Err(format!(
            "the rebuild in {} gave an archive with the SHA-256 {second}, not {first}: compare the \
             two archives with diffoscope",
            assets.display()
        )
        .into());
    }
    println!("rebuilt {} with the same SHA-256", release.archive);
    fs::remove_dir_all(&assets).context(format_args!("removing {} failed", assets.display()))?;
    Ok(())
}

fn package(dir: &Path, output: &Path, release: &Release<'_>) -> Result<()> {
    let archive = &release.archive;
    let commit = &release.commit;
    let dist = dir.join("dist");
    build(Some(dist.clone()), MUSL)?;
    write(&dist.join("commit"), format!("{commit}\n"))?;
    let license = root().join("dist/buildifier-LICENSE");
    fs::copy(&license, dist.join("buildifier-LICENSE"))
        .context(format_args!("copying {} failed", license.display()))?;
    // Strip the Go debug sections shipped in Buildifier's upstream release.
    let buildifier = format!("dist/bin/{}", install::File::Buildifier.name());
    let libdir = tools::rustc(&["--print", "target-libdir"])?;
    let tools_dir = Path::new(&libdir)
        .parent()
        .ok_or("rustc reported no tool directory")?;
    let mut strip = program(tools_dir.join("bin/rust-objcopy"), dir);
    ran(
        strip.args(["--strip-debug", &buildifier]),
        step(STEP_TIMEOUT),
    )?;

    create_archive(&dist, &dir.join(archive))?;
    let unpacked = dir.join("unpacked");
    fs::create_dir(&unpacked).context(format_args!("making {} failed", unpacked.display()))?;
    let mut tar = tools::bsdtar()?;
    tar.current_dir(dir).args([
        "--extract",
        "--xz",
        "--file",
        archive,
        "--directory",
        "unpacked",
    ]);
    ran(&mut tar, step(STEP_TIMEOUT))?;
    check(&unpacked, commit)?;

    let launcher = dir.join("pumpkin");
    write(&launcher, &release.launcher)?;
    // Through std, not `chmod`, as TigerBeetle's scripts make a file executable:
    // https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L251-L258
    fs::set_permissions(&launcher, Permissions::from_mode(0o755)).context(format_args!(
        "making {} executable failed",
        launcher.display()
    ))?;
    let pin = release.pin(dir)?;
    print!("{pin}");
    write(&dir.join("pumpkinversion"), pin)?;
    for name in ["pumpkin", "pumpkinversion", archive] {
        let (from, to) = (dir.join(name), output.join(name));
        fs::rename(&from, &to).context(format_args!(
            "moving {} to {} failed",
            from.display(),
            to.display()
        ))?;
    }
    Ok(())
}

fn create_archive(dist: &Path, archive: &Path) -> Result<()> {
    // build() sets the installed files' modes. Give the other members fixed modes as well.
    for (name, mode) in [
        ("bin", 0o755),
        ("buildifier-LICENSE", 0o644),
        ("commit", 0o644),
    ] {
        let path = dist.join(name);
        fs::set_permissions(&path, Permissions::from_mode(mode)).context(path.display())?;
    }
    let mut tar = tools::bsdtar()?;
    tar.current_dir(dist)
        .args(["--create", "--file"])
        .arg(archive)
        .args([
            "--format=gnutar",
            "--mtime=@0",
            "--uid=0",
            "--gid=0",
            "--uname=",
            "--gname=",
        ])
        .args(["--xz", "--options=xz:threads=1", "--no-recursion", "bin"]);
    // Name order keeps the archive compact and puts pumpkin before its admin hard link.
    let mut files = install::File::ALL;
    files.sort_unstable_by_key(|file| file.name());
    for file in files {
        tar.arg(Path::new("bin").join(file.name()));
    }
    tar.args(["buildifier-LICENSE", "commit"]);
    ran(&mut tar, step(STEP_TIMEOUT)).map(drop)
}

fn check(dir: &Path, commit: &str) -> Result<()> {
    if read_text(&dir.join("commit"))? != format!("{commit}\n") {
        return Err(format!("archived commit differs from the checkout's {commit}").into());
    }
    let pumpkin = install::File::Pumpkin.name();
    for file in install::File::ALL {
        let name = file.name();
        if file.is_link() {
            let inode = |name: &str| {
                let path = dir.join("bin").join(name);
                fs::metadata(&path)
                    .context(path.display())
                    .map(|it| it.ino())
            };
            if inode(name)? != inode(pumpkin)? {
                return Err(format!("archived bin/{name} is no hard link to bin/{pumpkin}").into());
            }
            continue;
        }
        if !file.is_executable() {
            let path = dir.join("bin").join(name);
            if fs::metadata(&path).context(path.display())?.len() == 0 {
                return Err(format!("archived bin/{name} is empty").into());
            }
            continue;
        }
        let digest = tools::sha256(&read_file(&dir.join("bin").join(name))?);
        println!("{digest}  bin/{name}");
        let mut described = program("file", dir);
        described
            .args(["--brief", &format!("bin/{name}")])
            .env("LC_ALL", "C");
        let elf = read(&mut described, STEP_TIMEOUT)?;
        if !(elf.starts_with("ELF 64-bit")
            && elf.contains("x86-64")
            && ["statically linked", "static-pie linked", "static linked"]
                .iter()
                .any(|kind| elf.contains(kind)))
        {
            return Err(format!("bin/{name} is {elf}: expected a static x86-64 ELF").into());
        }
    }
    let bin = dir.join("bin");
    let mut buildifier = program(bin.join(install::File::Buildifier.name()), dir);
    ran(buildifier.arg("--version"), step(STEP_TIMEOUT))?;
    let mut archived = program(bin.join(pumpkin), dir);
    let version = read(archived.arg("--version"), STEP_TIMEOUT)?;
    // The admin hard link must dispatch by its invocation name.
    let admin = install::File::PumpkinAdmin.name();
    let admin_version = read(program(bin.join(admin), dir).arg("--version"), STEP_TIMEOUT)?;
    if admin_version.strip_prefix(admin) != version.strip_prefix(pumpkin) {
        return Err(format!(
            "archived {admin} reports {admin_version:?}: expected {admin} with {pumpkin}'s version"
        )
        .into());
    }
    if !version.contains(&format!("({commit:.9} ")) {
        return Err(
            format!("archived pumpkin reports {version:?}: expected commit {commit}").into(),
        );
    }
    println!("{version}");
    Ok(())
}

fn publish_assets(dir: &Path, release: &Release<'_>) -> Result<()> {
    let Release {
        tag,
        commit,
        archive,
        launcher,
    } = release;
    if read_file(&dir.join("pumpkin"))? != *launcher {
        return Err(format!("pumpkin differs from dist/pumpkin at tag {tag}").into());
    }
    if read_text(&dir.join("pumpkinversion"))? != release.pin(dir)? {
        return Err(
            format!("pumpkinversion differs from the pin for tag {tag} and {archive}").into(),
        );
    }
    let mut tar = tools::bsdtar()?;
    tar.current_dir(dir).args([
        "--extract",
        "--to-stdout",
        "--xz",
        "--file",
        archive,
        "commit",
    ]);
    if captured(&mut tar)? != format!("{commit}\n").as_bytes() {
        return Err(format!("the commit in {archive} differs from tag {tag} ({commit})").into());
    }
    let mut create = program("gh", dir);
    create.args([
        "release",
        "create",
        tag,
        "--draft",
        "--verify-tag",
        "--title",
        tag,
    ]);
    ran(create.arg("--generate-notes"), step(STEP_TIMEOUT))?;
    let mut upload = program("gh", dir);
    upload.args([
        "release",
        "upload",
        tag,
        "pumpkin",
        "pumpkinversion",
        archive,
    ]);
    ran(&mut upload, step(STEP_TIMEOUT))?;
    let mut edit = program("gh", dir);
    edit.args(["release", "edit", tag, "--draft=false", "--latest=true"]);
    ran(&mut edit, step(STEP_TIMEOUT))?;
    Ok(())
}

fn program(program: impl AsRef<OsStr>, dir: &Path) -> Command {
    let mut command = process::command(program, Environment::Inherited);
    command.current_dir(dir);
    command
}

fn captured(command: &mut Command) -> Result<Vec<u8>> {
    let how = Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent);
    Ok(ran(command, how)?.stdout)
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    Ok(fs::read(path).context(format_args!("reading {} failed", path.display()))?)
}

fn read_text(path: &Path) -> Result<String> {
    Ok(fs::read_to_string(path).context(format_args!("reading {} failed", path.display()))?)
}

fn write(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    Ok(fs::write(path, contents).context(format_args!("writing {} failed", path.display()))?)
}
