//! Contributor tools are fetched on first use. Rustup installs nightly rustfmt and the other
//! downloads are pinned by URL and SHA-256.
//!
//! Rustup installs the toolchain that `rust-toolchain.toml` pins on first use the same way:
//! <https://github.com/rust-lang/rustup/blob/bb60b1e89cc01a682dd16f2854329030938d3fe3/src/config.rs#L810-L812>.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, process};

use sha2::{Digest as _, Sha256};
use stdx::process::{Bound, Echo, Environment, Failure, Run, Stream};

use crate::repo::STEP_TIMEOUT;
use crate::{Result, ran, root, step, target_dir};

mod replace;

pub(crate) use replace::replace;

/// `rustfmt.toml` sets nightly-only options.
pub(crate) const RUSTFMT_TOOLCHAIN: &str = "nightly-2026-11-07";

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

const MUSL_CC: &str = "musl-cc";
const HOST_CC: &str = "host-cc";
const ZIG_AR: &str = "zig-ar";

/// Runs xtask as a C toolchain driver when it is invoked under one of the names that
/// [`musl_build`] links it as, and returns to xtask's own commands under any other name. `main`
/// calls it first.
pub(crate) fn run_compiler_driver() -> Result<()> {
    let mut args = env::args_os();
    let name = args.next().map(PathBuf::from);
    // Zig enables UBSan for unoptimized C, such as a build script's, and links no runtime for it.
    let (tool, flags): (&str, &[&str]) = match name
        .as_deref()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
    {
        Some(MUSL_CC) => ("cc", &["--target=x86_64-linux-musl", "-fno-sanitize=all"]),
        // Rust's x86_64-unknown-linux-gnu target supports glibc 2.17 and later.
        Some(HOST_CC) => (
            "cc",
            &["--target=x86_64-linux-gnu.2.17", "-fno-sanitize=all"],
        ),
        Some(ZIG_AR) => ("ar", &[]),
        _ => return Ok(()),
    };
    let zig = env::var_os("PUMPKIN_ZIG").ok_or("compiler driver needs PUMPKIN_ZIG")?;
    // Zig takes the last target, after any triple supplied by cc-rs.
    let error = stdx::process::command(&zig, Environment::Inherited)
        .arg(tool)
        .args(args)
        .args(flags)
        .exec();
    Err(format!(
        "running {} {tool} failed: {error}",
        Path::new(&zig).display()
    )
    .into())
}

/// What a static build passes on from xtask's environment. The build sees no other variable, so
/// `RUSTFLAGS`, `CFLAGS`, `RUSTC_WRAPPER` and `CARGO_PROFILE_*` cannot change the binaries, as a
/// Bazel action inherits only the variables it is given:
/// <https://github.com/bazelbuild/bazel/blob/a765dc177f48efb4c9e1b980609b838c9ba27f42/src/main/java/com/google/devtools/build/lib/bazel/rules/BazelRuleClassProvider.java#L73-L86>.
const BUILD_ENVIRONMENT: &[&str] = &["HOME", "PATH", "RUSTUP_HOME", "TMPDIR"];

/// Naming the pinned toolchain keeps a `rustup override` from replacing it, and spares each rustup
/// proxy a search for `rust-toolchain.toml`.
fn build_environment() -> Result<Vec<(OsString, OsString)>> {
    let mut environment: Vec<(OsString, OsString)> = BUILD_ENVIRONMENT
        .iter()
        .filter_map(|name| Some((name.into(), env::var_os(name)?)))
        .collect();
    environment.push(("RUSTUP_TOOLCHAIN".into(), pinned_channel()?.into()));
    Ok(environment)
}

/// Uses the pinned Zig C toolchain and Rust linker for the static release binaries and for the
/// build scripts and proc macros that build them.
pub(crate) fn musl_build(build: &mut Command) -> Result<()> {
    // `cargo xtask build` makes three static builds, which share one environment.
    static ENVIRONMENT: OnceLock<std::result::Result<Vec<(OsString, OsString)>, String>> =
        OnceLock::new();
    let environment = ENVIRONMENT
        .get_or_init(|| musl_environment().map_err(|error| error.to_string()))
        .as_ref()
        .map_err(String::as_str)?;
    // Cargo reads the config in its working directory, in each directory above it and in its home,
    // and stable Cargo cannot skip them. Run from `/` with a home of its own, a static build reads
    // only the checkout's config, as a Bazel action sees only its declared inputs:
    // https://doc.rust-lang.org/cargo/reference/config.html#hierarchical-structure
    build
        .current_dir("/")
        .env_clear()
        .envs(environment.iter().map(|(name, value)| (name, value)))
        .arg("--manifest-path")
        .arg(root().join("Cargo.toml"))
        .arg("--config")
        .arg(root().join(".cargo/config.toml"));
    Ok(())
}

fn musl_environment() -> Result<Vec<(OsString, OsString)>> {
    let target = target_dir()?;
    // Cargo reads this from any working directory, and only root can write it.
    for system in ["/.cargo/config.toml", "/.cargo/config"] {
        if Path::new(system).exists() {
            return Err(format!("{system} would reach every static build: remove it").into());
        }
    }
    let sysroot = PathBuf::from(rustc(&["--print", "sysroot"])?);
    let version = rustc(&["--version", "--verbose"])?;
    pinned_toolchain(&sysroot, &version)?;
    let zig = fetched(ZIG)?;
    let zig_lib = zig.with_file_name("lib");
    let home = build_cargo_home(&target)?;
    let remaps = path_remaps(&target, &home, &zig_lib, &sysroot, &version)?;
    let mut environment = build_environment()?;
    let mut set = |name: &str, value: &OsStr| environment.push((name.into(), value.into()));
    // The caller's Cargo config, which the build does not read, may have moved the target
    // directory.
    set("CARGO_TARGET_DIR", target.as_os_str());
    set("CARGO_HOME", home.as_os_str());
    // Cargo splits its encoded flags only at unit separators, which no path holds.
    let rustflags: Vec<String> = (remaps.iter())
        .map(|(from, to)| format!("--remap-path-prefix={from}={to}"))
        .collect();
    set("CARGO_ENCODED_RUSTFLAGS", rustflags.join("\x1f").as_ref());
    set("CARGO_NET_OFFLINE", OsStr::new("true"));
    // Cargo and cc-rs take each tool as one executable path, with no arguments of its own, and
    // cc-rs tells a compiler's family from its file name. So each driver is xtask under a name
    // that run_compiler_driver turns into a Zig command with that tool's flags. A shell script for
    // each tool would also work, as cargo-zigbuild writes for `zig cc`, but would add generated
    // files and shell quoting.
    //
    // One executable that acts on the name it was invoked under is how rustup provides `cargo`
    // and `rustc`:
    // https://github.com/rust-lang/rustup/blob/08f60b0a9f445bf25153692139700a2cbc1a869b/src/bin/rustup-init.rs#L95-L119
    // cargo-zigbuild runs `zig ar` the same way, from links to its own executable:
    // https://github.com/rust-cross/cargo-zigbuild/blob/875d3aa050975e468e4771686f1cdbf35adaeccb/src/zig/wrapper.rs#L340-L345
    // https://github.com/rust-cross/cargo-zigbuild/blob/875d3aa050975e468e4771686f1cdbf35adaeccb/src/bin/cargo-zigbuild.rs#L103-L112
    // hermetic_cc_toolchain gives Bazel one Zig driver for each tool likewise:
    // https://github.com/uber/hermetic_cc_toolchain/blob/36d48af7004e66aa24ff8603cf3ecdcc342127ba/toolchain/zig-wrapper.zig#L17-L44
    let drivers = target.join("zig");
    fs::create_dir_all(&drivers)
        .map_err(|error| format!("making {} failed: {error}", drivers.display()))?;
    let xtask = env::current_exe()
        .map_err(|error| format!("finding xtask's own executable failed: {error}"))?;
    for name in [MUSL_CC, HOST_CC, ZIG_AR] {
        replace(&drivers.join(name), |path| symlink(&xtask, path))?;
    }
    let cache = drivers.join("cache");
    set("ZIG_LIB_DIR", zig_lib.as_os_str());
    set("ZIG_GLOBAL_CACHE_DIR", cache.as_os_str());
    set("ZIG_LOCAL_CACHE_DIR", cache.as_os_str());
    set("PUMPKIN_ZIG", zig.as_os_str());
    set(
        "CC_x86_64_unknown_linux_musl",
        drivers.join(MUSL_CC).as_os_str(),
    );
    set(
        "AR_x86_64_unknown_linux_musl",
        drivers.join(ZIG_AR).as_os_str(),
    );
    set(
        "CC_x86_64_unknown_linux_gnu",
        drivers.join(HOST_CC).as_os_str(),
    );
    set(
        "AR_x86_64_unknown_linux_gnu",
        drivers.join(ZIG_AR).as_os_str(),
    );
    set(
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
        drivers.join(HOST_CC).as_os_str(),
    );
    set(
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER",
        OsStr::new("rust-lld"),
    );
    let cflags = c_flags(&remaps);
    set("CFLAGS_x86_64_unknown_linux_musl", cflags.as_ref());
    set("CFLAGS_x86_64_unknown_linux_gnu", cflags.as_ref());
    Ok(environment)
}

/// Fetches the crates with the caller's Cargo home, and returns a home for the build that holds no
/// config and shares the caller's downloads.
fn build_cargo_home(target: &Path) -> Result<PathBuf> {
    let caller_home = cargo_home()?;
    fetch_crates(target, &caller_home)?;
    let home = target.join("cargo-home");
    fs::create_dir_all(&home)
        .map_err(|error| format!("making {} failed: {error}", home.display()))?;
    let registry = caller_home.join("registry");
    replace(&home.join("registry"), |path| symlink(&registry, path))?;
    Ok(home)
}

/// The flags of every C compilation in a static build.
fn c_flags(remaps: &[(String, String)]) -> String {
    // mimalloc prints __DATE__ and __TIME__. Redact them as Bazel's C toolchains do:
    // https://github.com/uber/hermetic_cc_toolchain/blob/36d48af7004e66aa24ff8603cf3ecdcc342127ba/toolchain/zig_cc_toolchain.bzl#L104-L110
    // Pass them in CFLAGS rather than through the drivers, because cc-rs reruns when CFLAGS change.
    let mut flags = vec![
        "-Wno-builtin-macro-redefined".to_owned(),
        "-D__DATE__=\"redacted\"".to_owned(),
        "-D__TIMESTAMP__=\"redacted\"".to_owned(),
        "-D__TIME__=\"redacted\"".to_owned(),
    ];
    // Debug info and __FILE__ would otherwise name the paths that rustc remaps.
    flags.extend((remaps.iter()).map(|(from, to)| format!("-ffile-prefix-map={from}={to}")));
    flags.join(" ")
}

/// Downloads with the caller's environment, so that a proxy works, as a Bazel repository rule does
/// before the offline build actions. A marker keyed by the inputs skips the fetch until they
/// change, as Bazel's repository marker files do:
/// <https://github.com/bazelbuild/bazel/blob/a765dc177f48efb4c9e1b980609b838c9ba27f42/src/main/java/com/google/devtools/build/lib/bazel/repository/DigestWriter.java#L108-L127>.
fn fetch_crates(target: &Path, cargo_home: &Path) -> Result<()> {
    let lock = root().join("Cargo.lock");
    let mut inputs =
        fs::read(&lock).map_err(|error| format!("reading {} failed: {error}", lock.display()))?;
    inputs.extend_from_slice(cargo_home.as_os_str().as_bytes());
    let markers = target.join("fetched");
    let marker = markers.join(sha256(&inputs));
    if marker.is_file() {
        return Ok(());
    }
    let mut fetch = crate::cargo(&["fetch", "--locked", "--target", crate::MUSL]);
    ran(&mut fetch, step(STEP_TIMEOUT))?;
    fs::create_dir_all(&markers)
        .map_err(|error| format!("making {} failed: {error}", markers.display()))?;
    fs::write(&marker, "")
        .map_err(|error| format!("writing {} failed: {error}", marker.display()).into())
}

pub(crate) fn rustc(args: &[&str]) -> Result<String> {
    let mut command = stdx::process::command("rustc", Environment::Only(&[]));
    command
        .envs(build_environment()?)
        .current_dir(root())
        .args(args);
    crate::read(&mut command, STEP_TIMEOUT)
}

fn pinned_channel() -> Result<String> {
    let file = root().join("rust-toolchain.toml");
    let text = fs::read_to_string(&file)
        .map_err(|error| format!("reading {} failed: {error}", file.display()))?;
    let table: toml::Table = toml::from_str(&text)
        .map_err(|error| format!("parsing {} failed: {error}", file.display()))?;
    let pinned = table
        .get("toolchain")
        .and_then(|toolchain| toolchain.get("channel"))
        .and_then(toml::Value::as_str)
        .ok_or_else(|| format!("{} pins no toolchain.channel", file.display()))?;
    Ok(pinned.to_owned())
}

/// The Rust downloads that static builds use, by the SHA-256 that the release's channel manifest
/// gives each `.tar.xz`, as `rules_rust` pins a toolchain's archives:
/// <https://github.com/bazelbuild/rules_rust/blob/17a9e1614a92926569d42b3d6a50f0f3c9f56103/rust/private/known_shas.bzl#L4143>.
/// With each change of `rust-toolchain.toml`, copy them from the release's manifest, such as
/// <https://static.rust-lang.org/dist/channel-rust-1.99.1.toml>.
const RUST_COMPONENTS: [(&str, &str, &str); 4] = [
    (
        "cargo",
        "x86_64-unknown-linux-gnu",
        "53f3521949404d595efb06a55c12c5658d4ed1c75566f33d3d514eaebe70bd8a",
    ),
    (
        "rust-std",
        "x86_64-unknown-linux-gnu",
        "109b074225bf5b9ea3820890876bfdf4ed161adbfaf94b2b4b5984c85ee5d958",
    ),
    (
        "rust-std",
        "x86_64-unknown-linux-musl",
        "1dd241eaeb19ff3b5180461c77bdee93d6cafc669eda9de834e7c06b0ec3ca95",
    ),
    (
        "rustc",
        "x86_64-unknown-linux-gnu",
        "2ff05ff9c08a90861e7f6e4065b40a8b87463b4576186fd613871c3e37f2091f",
    ),
];

/// Fails unless the rustc that static builds run came from [`RUST_COMPONENTS`]. Rustup keeps the
/// manifest that it checked those downloads against in the sysroot, and a rustc from elsewhere has
/// none, or one that names another version.
fn pinned_toolchain(sysroot: &Path, version: &str) -> Result<()> {
    let file = sysroot.join("lib/rustlib/multirust-channel-manifest.toml");
    let manifest = fs::read_to_string(&file).map_err(|error| {
        format!(
            "reading {} failed: {error}: put rustup's cargo and rustc first on PATH",
            file.display()
        )
    })?;
    let mut differ = Vec::new();
    for (package, target, pinned) in RUST_COMPONENTS {
        let header = format!("[pkg.{package}.target.{target}]");
        if manifest_value(&manifest, &header, "xz_hash") != Some(pinned) {
            differ.push(format!("{package} for {target}"));
        }
    }
    let running = version
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("rustc "));
    if running.is_none() || running != manifest_value(&manifest, "[pkg.rustc]", "version") {
        differ.push("the running rustc".to_owned());
    }
    if differ.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} differs from the Rust {} that RUST_COMPONENTS in xtask/src/tools.rs pins in {}: put \
         rustup's cargo and rustc first on PATH, or update the pins with rust-toolchain.toml",
        differ.join(", "),
        pinned_channel()?,
        sysroot.display()
    )
    .into())
}

/// The quoted value of `key` in the table that `header` opens in a channel manifest. `str::find`
/// runs optimized in debug builds of xtask, where scanning the whole 1 MiB manifest by lines does
/// not.
fn manifest_value<'a>(manifest: &'a str, header: &str, key: &str) -> Option<&'a str> {
    let header = format!("\n{header}\n");
    let start = format!("\n{manifest}").find(&header)? + header.len() - 1;
    let table = &manifest[start..];
    let table = &table[..table.find("\n[").unwrap_or(table.len())];
    (table.lines()).find_map(|line| {
        line.strip_prefix(key)?
            .strip_prefix(" = \"")?
            .strip_suffix('"')
    })
}

/// The caller's Cargo home, by its canonical path.
pub(crate) fn cargo_home() -> Result<PathBuf> {
    let home = env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")))
        .ok_or("cannot locate Cargo's source cache: set CARGO_HOME")?;
    let home = root().join(home);
    home.canonicalize()
        .map_err(|error| format!("resolving {} failed: {error}", home.display()).into())
}

/// The build machine's path prefixes that static builds replace, and their replacements.
fn path_remaps(
    target: &Path,
    cargo_home: &Path,
    zig_lib: &Path,
    sysroot: &Path,
    version: &str,
) -> Result<Vec<(String, String)>> {
    let hash = version
        .lines()
        .find_map(|line| line.strip_prefix("commit-hash: "))
        .ok_or("rustc reported no commit hash")?;
    let mut remaps = vec![
        (root().to_owned(), ".".to_owned()),
        (cargo_home.to_owned(), "/cargo".to_owned()),
        (target.to_owned(), "/target".to_owned()),
        // With rust-src installed rustc uses its local paths. Otherwise it uses /rustc/<hash>.
        (
            sysroot.join("lib/rustlib/src/rust"),
            format!("/rustc/{hash}"),
        ),
        (zig_lib.to_owned(), "/zig".to_owned()),
    ];
    // rustc and Clang's debug info apply the last rule that matches, and Clang's __FILE__ the
    // longest, so a prefix inside another, such as a cache in the checkout, comes after it:
    // https://github.com/llvm/llvm-project/blob/2078da43e25a4623cab2d0d60decddf709aaea28/clang/lib/CodeGen/CGDebugInfo.cpp#L626
    // https://github.com/llvm/llvm-project/blob/2078da43e25a4623cab2d0d60decddf709aaea28/clang/include/clang/Basic/LangOptions.h#L592
    remaps.sort_by_key(|(from, _)| from.components().count());
    (remaps.into_iter())
        .map(|(from, to)| {
            // cc-rs splits CFLAGS at whitespace, and Cargo its encoded flags at unit separators.
            let path = from
                .to_str()
                .filter(|path| !path.contains(|c: char| c.is_whitespace() || c == '\x1f'))
                .ok_or_else(|| {
                    format!(
                        "cannot pass {} to the compilers: use a UTF-8 path without whitespace",
                        from.display()
                    )
                })?;
            Ok((path.to_owned(), to))
        })
        .collect()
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
