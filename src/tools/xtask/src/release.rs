use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Command;

use markdown::Link;
use stdx::Context as _;
use stdx::process::{self, Bound, Echo, Environment, Run};

use crate::repo::{Repo, SHIPPED, STEP_TIMEOUT, UNSHIPPED};
use crate::{Result, build, embedded, ran, read, root, step, tools};

const LAUNCHER: &str = "src/tools/xtask/src/release/pumpkin";

enum Shipped {
    Directory,
    File { blob: String, mode: u32 },
}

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

pub fn run(tag: &str, publish: bool, reproduce: bool) -> Result<()> {
    if publish && reproduce {
        return Err("choose either --publish or --reproduce".into());
    }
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
    let mut show = repo.command(["show", &format!("{commit}:{LAUNCHER}")]);
    let launcher = captured(&mut show)?;
    let release = Release {
        tag,
        commit,
        archive: format!("pumpkin-{tag}-{}.tar.xz", install::TARGET_TRIPLE),
        launcher,
    };

    let output = root().join("target/release-assets").join(tag);
    if publish {
        return publish_assets(&output, &release);
    }

    fs::create_dir_all(&output).context(format_args!("making {} failed", output.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(".build.")
        .tempdir_in(&output);
    let staging = staging.context(format_args!(
        "making a directory in {} failed",
        output.display()
    ))?;
    package(staging.path(), &output, &release)?;
    if reproduce {
        compare_published(&output, staging.path(), &release)?;
    }
    Ok(staging
        .close()
        .context("removing the staging directory failed")?)
}

fn compare_published(rebuilt: &Path, published: &Path, release: &Release<'_>) -> Result<()> {
    let mut download = program("gh", root());
    download
        .args([
            "release",
            "download",
            release.tag,
            "--pattern",
            "pumpkinversion",
            "--pattern",
            &release.archive,
            "--dir",
        ])
        .arg(published);
    ran(&mut download, step(STEP_TIMEOUT))?;
    for name in ["pumpkinversion", &release.archive] {
        let expected = read_file(&published.join(name))?;
        let actual = read_file(&rebuilt.join(name))?;
        if actual != expected {
            return Err(format!(
                "{name} differs for tag {}: published SHA-256 {}, rebuilt SHA-256 {}",
                release.tag,
                tools::sha256(&expected),
                tools::sha256(&actual),
            )
            .into());
        }
    }
    Ok(())
}

fn package(dir: &Path, output: &Path, release: &Release<'_>) -> Result<()> {
    let archive = &release.archive;
    let commit = &release.commit;
    let dist = dir.join("dist");
    build(Some(dist.clone()), install::TARGET_TRIPLE)?;
    write(&dist.join("commit"), format!("{commit}\n"))?;
    let license = root().join("src/tools/xtask/src/release/buildifier-LICENSE");
    fs::copy(&license, dist.join("buildifier-LICENSE"))
        .context(format_args!("copying {} failed", license.display()))?;
    let authored = for_authors(&dist, release)?;
    create_archive(&dist, &dir.join(archive), &authored)?;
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
    write(&dir.join("pumpkinversion"), release.pin(dir)?)?;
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

fn for_authors(dist: &Path, release: &Release<'_>) -> Result<Vec<String>> {
    let repo = Repo { root: root() };
    let mut tree = repo.command(["ls-tree", "-r", "-t", "-z", &release.commit, "--"]);
    let listed = String::from_utf8(captured(tree.args(SHIPPED))?)
        .map_err(|_| "git ls-tree printed a path that isn't UTF-8")?;
    let mut entries = Vec::new();
    for record in listed.split_terminator('\0') {
        let Some((about, path)) = record.split_once('\t') else {
            return Err(format!("git ls-tree printed {record:?}, which names no path").into());
        };
        let under = |unshipped: &str| {
            path.strip_prefix(unshipped)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        if UNSHIPPED.into_iter().any(under) {
            continue;
        }
        let shipped = match about.split(' ').collect::<Vec<_>>()[..] {
            ["040000", "tree", _] => Shipped::Directory,
            [mode @ ("100644" | "100755"), "blob", blob] => Shipped::File {
                blob: blob.to_owned(),
                mode: if mode == "100755" { 0o755 } else { 0o644 },
            },
            _ => {
                return Err(format!(
                    "{path} is `{about}` in Git: ship only directories and regular files"
                )
                .into());
            }
        };
        entries.push((path, shipped));
    }
    let paths: BTreeSet<&str> = entries.iter().map(|(path, _)| *path).collect();
    let mut names = Vec::new();
    for (path, shipped) in &entries {
        let to = dist.join(path);
        let mode = match shipped {
            Shipped::Directory => {
                fs::create_dir(&to).context(format_args!("making {} failed", to.display()))?;
                0o755
            }
            Shipped::File { blob, mode } => {
                let contents = captured(&mut repo.command(["cat-file", "blob", blob]))?;
                if Path::new(path).extension() == Some("md".as_ref()) {
                    write(&to, linked_out(path, contents, &paths, release.tag)?)?;
                } else {
                    write(&to, contents)?;
                }
                *mode
            }
        };
        fs::set_permissions(&to, Permissions::from_mode(mode)).context(to.display())?;
        names.push((*path).to_owned());
    }
    Ok(names)
}

fn linked_out(
    document: &str,
    text: Vec<u8>,
    shipped: &BTreeSet<&str>,
    tag: &str,
) -> Result<String> {
    let text = String::from_utf8(text).map_err(|_| format!("{document} isn't UTF-8"))?;
    let mut linked = String::new();
    let mut copied = 0;
    for Link {
        line,
        column,
        target,
        image,
    } in markdown::links(&text)
    {
        let path = &target[..target.find(['?', '#']).unwrap_or(target.len())];
        if path.is_empty() || markdown::external(target) {
            continue;
        }
        let resolved = markdown::resolved(document, path);
        let file = markdown::resolved(document, &markdown::decoded(path));
        let (Some(resolved), Some(file)) = (resolved, file) else {
            return Err(format!(
                "{document}:{line}:{column}: a link to `{target}`, which leaves the repository"
            )
            .into());
        };
        if shipped.contains(file.as_str()) {
            continue;
        }
        let at = markdown::offset(&text, path);
        let kind = if image { "raw" } else { "blob" };
        linked.push_str(&text[copied..at]);
        write!(
            linked,
            "{}/{kind}/{tag}/{resolved}",
            install::REPOSITORY_URL
        )?;
        copied = at + path.len();
    }
    linked.push_str(&text[copied..]);
    Ok(linked)
}

fn create_archive(dist: &Path, archive: &Path, authored: &[String]) -> Result<()> {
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
    let mut files = install::File::ALL;
    files.sort_unstable_by_key(|file| file.name());
    for file in files {
        tar.arg(Path::new("bin").join(file.name()));
    }
    tar.args(["buildifier-LICENSE", "commit"]).args(authored);
    ran(&mut tar, step(STEP_TIMEOUT)).map(drop)
}

fn check(dir: &Path, commit: &str) -> Result<()> {
    if read_text(&dir.join("commit"))? != format!("{commit}\n") {
        return Err(format!("archived commit differs from the checkout's {commit}").into());
    }
    let pumpkin = install::File::Pumpkin.name();
    for file in install::File::ALL {
        let name = file.name();
        if file == install::File::PumpkinAdmin {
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
        static_elf(&Path::new("bin").join(name), dir)?;
    }
    let bin = dir.join("bin");
    let cache = dir.join("cache");
    write(&dir.join("formatted.star"), "X = 1\n")?;
    let mut formatted = program(bin.join(pumpkin), dir);
    formatted
        .args(["fmt", "--check", "formatted.star"])
        .env("XDG_CACHE_HOME", &cache);
    ran(&mut formatted, step(STEP_TIMEOUT))?;
    let extracting = cache.join("pumpkin/install");
    let entries = fs::read_dir(&extracting).context(extracting.display())?;
    let mut dirs = entries.filter_map(|entry| Some(entry.ok()?.path()));
    let Some(extracted) = dirs.find(|path| path.is_dir()) else {
        return Err(format!("archived bin/{pumpkin} extracted nothing").into());
    };
    for name in embedded::executables() {
        static_elf(&extracted.join(name), dir)?;
    }
    let mut archived = program(bin.join(pumpkin), dir);
    let version = read(archived.arg("--version"), STEP_TIMEOUT)?;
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
    shipped_for_authors(dir, &bin.join(pumpkin))?;
    println!("{version}");
    Ok(())
}

fn static_elf(path: &Path, dir: &Path) -> Result<()> {
    let mut described = program("file", dir);
    described.arg("--brief").arg(path).env("LC_ALL", "C");
    let elf = read(&mut described, STEP_TIMEOUT)?;
    if !(elf.starts_with("ELF 64-bit")
        && elf.contains("x86-64")
        && ["statically linked", "static-pie linked", "static linked"]
            .iter()
            .any(|kind| elf.contains(kind)))
    {
        return Err(format!("{} is {elf}: expected a static x86-64 ELF", path.display()).into());
    }
    Ok(())
}

fn shipped_for_authors(dir: &Path, pumpkin: &Path) -> Result<()> {
    for path in SHIPPED {
        if fs::symlink_metadata(dir.join(path)).is_err() {
            return Err(format!("the archive lacks {path}, which authors read").into());
        }
    }
    for path in UNSHIPPED {
        if fs::symlink_metadata(dir.join(path)).is_ok() {
            return Err(format!("the archive holds {path}, which only contributors read").into());
        }
    }
    let docs = dir.join("docs");
    let docs = fs::canonicalize(&docs).context(docs.display())?;
    let help = read(program(pumpkin, dir).arg("help"), STEP_TIMEOUT)?;
    if !help
        .lines()
        .any(|line| Path::new(line.trim_start()) == docs)
    {
        return Err(format!(
            "archived pumpkin's help doesn't name its docs, {}",
            docs.display()
        )
        .into());
    }
    let examples = docs.join("examples");
    let lookup = |name: &str, expected: &Path| -> Result<String> {
        let path = read(
            program(pumpkin, dir).args(["examples", "--path", name]),
            STEP_TIMEOUT,
        )?;
        if Path::new(&path) != expected {
            return Err(format!(
                "archived example `{name}` resolves to {path:?}, expected {}",
                expected.display()
            )
            .into());
        }
        Ok(path)
    };
    let entry = lookup("hello", &examples.join("hello/task.star"))?;
    let config = lookup("containerd.toml", &examples.join("containerd.toml"))?;
    let mut check = program(pumpkin, dir);
    check
        .args(["check", &entry, "--config", &config])
        .env("XDG_CACHE_HOME", dir.join("cache"));
    ran(&mut check, step(STEP_TIMEOUT))?;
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
        return Err(format!("pumpkin differs from {LAUNCHER} at tag {tag}").into());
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
