//! Contributor tools are fetched on first use. Rustup installs nightly rustfmt and the other
//! downloads are pinned by URL and SHA-256.
//!
//! Rustup installs the toolchain that `rust-toolchain.toml` pins on first use the same way:
//! <https://github.com/rust-lang/rustup/blob/bb60b1e89cc01a682dd16f2854329030938d3fe3/src/config.rs#L810-L812>.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, process};

use sha2::{Digest as _, Sha256};
use stdx::process::{Bound, Echo, Environment, Failure, Run, Stream};

use crate::repo::STEP_TIMEOUT;
use crate::{Result, ran, root, step, target_dir};

mod replace;

pub(crate) use replace::replace;

/// `.rustfmt.toml` sets nightly-only options.
pub(crate) const RUSTFMT_TOOLCHAIN: &str = "nightly-2026-12-17";

/// A Linux x86-64 tool release fetched by [`fetched`].
#[derive(Clone, Copy)]
pub(crate) struct Release {
    name: &'static str,
    version: &'static str,
    url: &'static str,
    sha256: &'static str,
    /// Path to the executable within an archive.
    member: Option<&'static str>,
}

/// Statically linked libarchive and liblzma. The SHA-256 is the GitHub release asset's digest.
const BSDTAR: Release = Release {
    name: "bsdtar",
    version: "3.8.1-3",
    url: "https://github.com/hermeticbuild/bsdtar-prebuilt/releases/download/v3.8.1-3/tar_linux_amd64",
    sha256: "ae24dbc3ecf6ad628c2fdd205a52347fd4446589e750469766669e25cb80e22b",
    member: None,
};

pub(crate) const BUILDIFIER: Release = Release {
    name: "buildifier",
    version: "10.2.0",
    url: "https://github.com/bazel-contrib/buildtools/releases/download/v10.2.0/buildifier-linux-amd64",
    sha256: "470844069d710d0b7740e55007071c63e4d00be89a833dce5d1a91790e84dc28",
    member: None,
};

/// The digest comes from the release's `SHASUMS256.txt`, beside the archive on nodejs.org.
pub(crate) const NODE: Release = Release {
    name: "node",
    version: "24.22.3",
    url: "https://nodejs.org/dist/v24.22.3/node-v24.22.3-linux-x64.tar.xz",
    sha256: "4f2b175a6d53a5c617a80dba2676238a0688cef28c6da4eba35c7d844e66fcfb",
    member: Some("node-v24.22.3-linux-x64/bin/node"),
};

/// The npm package's CLI requires [`NODE`]. npm publishes no SHA-256, so the digest is the
/// download's, once its SHA-512 matches the `dist.integrity` that `npm view prettier@<version>`
/// gives.
pub(crate) const PRETTIER: Release = Release {
    name: "prettier",
    version: "3.10.1",
    url: "https://registry.npmjs.org/prettier/-/prettier-3.10.1.tgz",
    sha256: "8625d008f4f0d7d513509ecc269b4b2a551a6f1ea3a57ac880e13e84a434213c",
    member: Some("package/bin/prettier.cjs"),
};

pub(crate) const TSC: Release = Release {
    name: "tsc",
    version: "7.0.2",
    url: "https://github.com/microsoft/TypeScript/releases/download/v7.0.2/typescript-linux-x64.tgz",
    sha256: "7ecad6f67377e831856367ab062ef394f21506a611405bf8ac0ff039348637d3",
    member: Some("package/lib/tsc"),
};

const ZIG: Release = Release {
    name: "zig",
    version: "0.16.0",
    url: "https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz",
    sha256: "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
    member: Some("zig-x86_64-linux-0.16.0/zig"),
};

/// The digest comes from nextest's published `.sha256` file.
pub(crate) const NEXTEST: Release = Release {
    name: "cargo-nextest",
    version: "0.9.151",
    url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.151/cargo-nextest-0.9.151-x86_64-unknown-linux-musl.tar.gz",
    sha256: "6b284d6fde9670dfb6ee10ea9d9abbc85f95643d3f592472d420d82e257b3a6c",
    member: Some("cargo-nextest"),
};

/// CI tests the minimum Terraform version in `deploy/aws/versions.tf`. The digest comes from
/// the release's signed `SHA256SUMS`.
pub(crate) const TERRAFORM: Release = Release {
    name: "terraform",
    version: "1.15.9",
    url: "https://releases.hashicorp.com/terraform/1.15.9/terraform_1.15.9_linux_amd64.zip",
    sha256: "76edd0b22d2f27d3d2e097cd793209646f719cf60f02ff3af626b07361137da1",
    member: Some("terraform"),
};

/// CI tests the minimum AWS provider version in `deploy/aws/versions.tf`, also pinned in
/// `deploy/aws/examples/team`. The digest comes from the release's signed `SHA256SUMS`.
const AWS_PROVIDER: Release = Release {
    name: "terraform-provider-aws",
    version: "6.72.0",
    url: "https://releases.hashicorp.com/terraform-provider-aws/6.72.0/terraform-provider-aws_6.72.0_linux_amd64.zip",
    sha256: "2ffb6b2caaf320b61b406cff192d6e4303b64e32990b69384a056fe5af3d015b",
    member: Some("terraform-provider-aws_v6.72.0_x5"),
};

const RELEASES: [Release; 9] = [
    BSDTAR,
    BUILDIFIER,
    NODE,
    PRETTIER,
    TSC,
    ZIG,
    NEXTEST,
    TERRAFORM,
    AWS_PROVIDER,
];

const HOST_CC: &str = "host-cc";
const MUSL_CC: &str = "musl-cc";

pub(crate) fn run_compiler_driver() -> Result<()> {
    let mut args = env::args_os();
    let invoked = args.next().map(PathBuf::from);
    let flags: &[&str] = match invoked
        .as_deref()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
    {
        Some(HOST_CC) => &["--target=x86_64-linux-gnu.2.17"],
        Some(MUSL_CC) => &["--target=x86_64-linux-musl", "-fno-sanitize=all"],
        _ => return Ok(()),
    };
    let zig = env::var_os("PUMPKIN_ZIG").ok_or("compiler driver needs PUMPKIN_ZIG")?;
    // Zig uses the last target, including when cc-rs supplies one.
    let error = stdx::process::command(&zig, Environment::Inherited)
        .arg("cc")
        .args(args)
        .args(flags)
        .exec();
    Err(format!("running {} cc failed: {error}", Path::new(&zig).display()).into())
}

/// Uses the pinned Zig C compiler and Rust linker for the static release binaries.
pub(crate) fn musl_build(build: &mut Command) -> Result<()> {
    let zig = fetched(ZIG)?;
    let target = target_dir()?;
    musl_rustflags(build, &target)?;
    let drivers = target.join("musl-cc");
    fs::create_dir_all(&drivers)
        .map_err(|error| format!("making {} failed: {error}", drivers.display()))?;
    let xtask = env::current_exe()?;
    for name in [HOST_CC, MUSL_CC] {
        // A hard link survives Cargo replacing xtask. Copy the running image if its name
        // has already disappeared or the target is on another filesystem.
        replace(&drivers.join(name), |path| {
            fs::hard_link(&xtask, path).or_else(|_| fs::copy("/proc/self/exe", path).map(drop))
        })?;
    }
    build
        .env("ZIG_LIB_DIR", zig.with_file_name("lib"))
        .env("ZIG_GLOBAL_CACHE_DIR", target.join("musl-cc/cache"))
        .env("PUMPKIN_ZIG", &zig)
        .env("CC_x86_64_unknown_linux_musl", drivers.join(MUSL_CC))
        // Keep the executable path intact even when the cache directory contains spaces.
        .env("AR_x86_64_unknown_linux_musl", &zig)
        .env("ARFLAGS_x86_64_unknown_linux_musl", "ar")
        .env(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            drivers.join(HOST_CC),
        )
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        // mimalloc prints __DATE__ and __TIME__. cc-rs tracks CFLAGS for warm builds.
        .env(
            "CFLAGS_x86_64_unknown_linux_musl",
            "-Xclang -source-date-epoch -Xclang 0",
        );
    Ok(())
}

pub(crate) fn rustc(args: &[&str]) -> Result<String> {
    let mut command = stdx::process::command("rustc", Environment::Inherited);
    crate::read(command.current_dir(root()).args(args), STEP_TIMEOUT)
}

fn musl_rustflags(build: &mut Command, target: &Path) -> Result<()> {
    let cargo_home = env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")))
        .ok_or("cannot locate Cargo's source cache: set CARGO_HOME")?;
    let sysroot = rustc(&["--print", "sysroot"])?;
    let version = rustc(&["--version", "--verbose"])?;
    let hash = version
        .lines()
        .find_map(|line| line.strip_prefix("commit-hash: "))
        .ok_or("rustc reported no commit hash")?;
    // With rust-src installed rustc uses its local paths. Otherwise it uses /rustc/<hash>.
    let sources = Path::new(&sysroot).join("lib/rustlib/src/rust");
    let cargo_home = root().join(cargo_home);
    let canonical_home = cargo_home
        .canonicalize()
        .map_err(|error| format!("resolving {} failed: {error}", cargo_home.display()))?;
    build.env("CARGO_HOME", &canonical_home);
    let rust_sources = format!("/rustc/{hash}");
    let mut remaps = [
        (root(), "."),
        (&canonical_home, "/cargo"),
        (target, "/target"),
        (&sources, rust_sources.as_str()),
    ];
    // rustc applies the last matching rule. A cache may live inside the checkout.
    remaps.sort_by_key(|(from, _)| from.components().count());
    // An inherited RUSTFLAGS (even an empty one) takes precedence over target rustflags in
    // Cargo config. Use Cargo's encoded form so static builds always get these exact flags.
    let mut flags = Vec::new();
    for (from, to) in remaps {
        let path = from
            .to_str()
            .filter(|s| !s.contains('\x1f'))
            .ok_or_else(|| {
                format!(
                    "cannot pass {} to Cargo: use a UTF-8 path without unit separators",
                    from.display()
                )
            })?;
        flags.push(format!("--remap-path-prefix={path}={to}"));
    }
    build.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    Ok(())
}

/// Prepares a `-plugin-dir` for registry-free `terraform init`.
pub(crate) fn terraform_plugins() -> Result<PathBuf> {
    let provider = fetched(AWS_PROVIDER)?;
    let plugins = target_dir()?.join("terraform-plugins");
    let dir = plugins
        .join("registry.terraform.io/hashicorp/aws")
        .join(AWS_PROVIDER.version);
    fs::create_dir_all(&dir)
        .map_err(|error| format!("making {} failed: {error}", dir.display()))?;
    // Linking to the unpacked provider preserves the hash from registry-generated lockfiles, as
    // Terraform's unpacked layout holds what the provider's zip holds:
    // https://github.com/hashicorp/web-unified-docs/blob/45e8f63984f52111e8efbb7610095c195d31427a/content/terraform/v1.15.x/docs/cli/config/config-file.mdx#L259-L270
    let Some(entry) = provider.parent() else {
        unreachable!(
            "{} has no parent, though `fetched` returns the release's cache entry joined with \
             its member, which names a file at the top of the zip",
            provider.display()
        )
    };
    replace(&dir.join("linux_amd64"), |made| symlink(entry, made))?;
    Ok(plugins)
}

pub(crate) fn install() -> Result<()> {
    rustfmt()?;
    for release in RELEASES {
        let path = fetched(release)?;
        println!(
            "xtask: {} {} is at {}",
            release.name,
            release.version,
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn rustfmt() -> Result<()> {
    let mut which = rustup(&["which", "--toolchain", RUSTFMT_TOOLCHAIN, "rustfmt"]);
    which.env("RUSTUP_AUTO_INSTALL", "0");
    let quiet = Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent)
        .stdout(Stream::Discarded)
        .stderr(Stream::Discarded);
    match stdx::process::run(&mut which, quiet) {
        Ok(_) => return Ok(()),
        Err(Failure::Exited { .. }) => {}
        Err(failure) => return Err(failure.to_string().into()),
    }
    let install = ["toolchain", "install", RUSTFMT_TOOLCHAIN];
    let mut install = rustup(&install);
    install.args(["--profile", "minimal", "--component", "rustfmt"]);
    ran(&mut install, step(STEP_TIMEOUT)).map(drop)
}

fn rustup(args: &[&str]) -> Command {
    let mut rustup = stdx::process::command("rustup", Environment::Inherited);
    rustup.current_dir(root()).args(args);
    rustup
}

/// Returns the executable in the shared cache, verifying the download on the first fetch.
pub(crate) fn fetched(release: Release) -> Result<PathBuf> {
    let Release {
        name,
        version,
        url,
        sha256,
        member,
    } = release;
    let cache = cache()?;
    // Each entry is keyed by its SHA-256 and staged under a unique name, as Bazel's repository
    // cache keys a download and names its temporary file:
    // https://github.com/bazelbuild/bazel/blob/7108c77007efc6f3162e127f252707e9ab743d36/src/main/java/com/google/devtools/build/lib/bazel/repository/cache/RepositoryCache.java#L231-L236
    let entry = cache.join(sha256);
    let file = url.rsplit('/').next().unwrap_or(name);
    let path = entry.join(member.unwrap_or(file));
    if path.is_file() {
        return Ok(path);
    }
    let again = || format!("remove {} to fetch it again", entry.display());
    if entry.exists() {
        return Err(format!("{} lacks {name} {version}: {}", entry.display(), again()).into());
    }
    let (os, arch) = (env::consts::OS, env::consts::ARCH);
    if (os, arch) != ("linux", "x86_64") {
        return Err(format!(
            "{name} is pinned for Linux on x86-64 alone, not for {os} on {arch}: build Pumpkin \
             there"
        )
        .into());
    }
    eprintln!("xtask: fetching {name} {version} from {url}");
    fs::create_dir_all(&cache)
        .map_err(|error| format!("making {} failed: {error}", cache.display()))?;
    // Stage beside the cache entry and rename only when complete, so concurrent readers see a
    // complete release. Include time in the staging name because PIDs repeat across namespaces.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let staging = format!(".{sha256}.{}.{}", process::id(), nanos.as_nanos());
    let staging = cache.join(staging);
    fs::create_dir(&staging)
        .map_err(|error| format!("making {} failed: {error}", staging.display()))?;
    let download = staging.join(file);
    let staged = staging.join(member.unwrap_or(file));
    let fetched = fetch(release, &download)
        .and_then(|()| match member {
            None => Ok(()),
            Some(_) => unpack(&download, &staging),
        })
        // Checkouts can hard-link the executable, so keep the shared inode read-only, as Go's
        // module cache makes what it unpacks:
        // https://github.com/golang/go/blob/46b62495e1bf4d56e0313320772ae588d9119aed/src/cmd/go/internal/modfetch/fetch.go#L501-L522
        .and_then(|()| {
            fs::set_permissions(&staged, Permissions::from_mode(0o555)).map_err(|error| {
                format!("{url} holds no {name} at {}: {error}", staged.display()).into()
            })
        })
        .and_then(|()| match fs::rename(&staging, &entry) {
            Ok(()) => Ok(()),
            // Another fetch may have installed this release first.
            Err(_) if path.is_file() => Ok(()),
            Err(error) => Err(format!(
                "renaming {} to {} failed: {error}: {}",
                staging.display(),
                entry.display(),
                again()
            )
            .into()),
        });
    let _ = fs::remove_dir_all(&staging);
    fetched?;
    Ok(path)
}

fn cache() -> Result<PathBuf> {
    // The XDG Base Directory Specification says to ignore a relative path, and to use
    // `$HOME/.cache` when the variable is unset or empty.
    let dir = match env::var_os("XDG_CACHE_HOME").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir,
        _ => match env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".cache"),
            _ => {
                return Err(
                    "no cache directory is set: set XDG_CACHE_HOME to an absolute path or set HOME"
                        .into(),
                );
            }
        },
    };
    Ok(dir.join("pumpkin/tools"))
}

fn fetch(release: Release, to: &Path) -> Result<()> {
    let Release {
        name,
        version,
        url,
        sha256,
        member: _,
    } = release;
    let mut curl = stdx::process::command("curl", Environment::Inherited);
    curl.args(["--location", "--silent", "--show-error", "--fail"])
        .args(["--proto", "=https", "--tlsv1.2", "--output"])
        .arg(to)
        .arg(url);
    ran(&mut curl, step(STEP_TIMEOUT)).map_err(|error| {
        format!(
            "{error}: fetch {name} once online, or fetch every tool before going offline with \
             `cargo xtask install-tools`"
        )
    })?;
    let bytes =
        fs::read(to).map_err(|error| format!("reading {} failed: {error}", to.display()))?;
    let found = self::sha256(&bytes);
    if found != sha256 {
        return Err(format!(
            "{url} has the SHA-256 {found}, not the pinned {sha256}: the download is not \
             {name} {version}"
        )
        .into());
    }
    Ok(())
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    let mut hex = String::new();
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn bsdtar() -> Result<Command> {
    Ok(stdx::process::command(
        fetched(BSDTAR)?,
        Environment::Only(&[]),
    ))
}

/// Unpacks `archive` into `dir`, as a zip if its name ends in `.zip` and as a tar otherwise, then
/// removes the archive.
pub(crate) fn unpack(archive: &Path, dir: &Path) -> Result<()> {
    let mut unpack = if archive.extension() == Some(OsStr::new("zip")) {
        // Info-ZIP's unzip has no long options.
        let mut unzip = stdx::process::command("unzip", Environment::Inherited);
        unzip.arg("-q").arg(archive).arg("-d").arg(dir);
        unzip
    } else {
        let mut tar = if archive.extension() == Some(OsStr::new("xz")) {
            bsdtar()?
        } else {
            stdx::process::command("tar", Environment::Inherited)
        };
        tar.args(["--extract", "--file"])
            .arg(archive)
            .arg("--directory")
            .arg(dir);
        tar
    };
    ran(&mut unpack, step(STEP_TIMEOUT))?;
    fs::remove_file(archive)
        .map_err(|error| format!("removing {} failed: {error}", archive.display()).into())
}
