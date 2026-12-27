use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use process::Environment;

use crate::repo::STEP_TIMEOUT;
use crate::{Result, built_binary, cargo, ran, release_binary, root, step, tools};

#[expect(dead_code, reason = "xtask builds the files by the list alone")]
#[path = "../../../app/embedded/build/files.rs"]
mod files;

use files::{FILES, File, Source};

const DIR: &str = env!("PUMPKIN_EMBEDDED");

const PT_INTERP: u32 = 3;

pub fn executables() -> impl Iterator<Item = &'static str> {
    let executable = |file: &&File| !matches!(file.source, Source::ModalHelper);
    FILES.iter().filter(executable).map(|file| file.name)
}

#[derive(Clone, Copy)]
pub enum Profile {
    Debug,
    Release,
}

impl Profile {
    fn directories(self) -> &'static [&'static str] {
        match self {
            Self::Debug => &["debug"],
            Self::Release => &["release", "debug"],
        }
    }
}

pub fn build(profile: Profile) -> Result<&'static Path> {
    let dirs: Vec<PathBuf> = (profile.directories().iter())
        .map(|name| Path::new(DIR).join(name))
        .collect();
    for dir in &dirs {
        fs::create_dir_all(dir)
            .map_err(|error| format!("making {} failed: {error}", dir.display()))?;
    }
    let packages = (FILES.iter())
        .filter(|file| matches!(file.source, Source::Package))
        .map(|file| file.name);
    match profile {
        Profile::Debug => {
            // Select the workspace so Cargo unifies dependency features as it does for the tests.
            let mut build = cargo(&["build", "--locked", "--workspace"]);
            for name in packages.clone() {
                build.args(["--bin", name]);
            }
            let artifacts = crate::executables(build)?;
            for name in packages {
                let path = built_binary(&artifacts, name)?;
                place(&dirs, name, &read(&path)?)?;
            }
        }
        Profile::Release => {
            for name in packages {
                let path = release_binary(name, install::TARGET_TRIPLE)?;
                let bytes = read(&path)?;
                statically_linked(&bytes).map_err(|wrong| format!("{} {wrong}", path.display()))?;
                place(&dirs, name, &bytes)?;
            }
        }
    }
    for file in &FILES {
        if matches!(file.source, Source::Buildifier) {
            place(&dirs, file.name, &buildifier(&dirs[0], file.name)?)?;
        }
    }
    Ok(Path::new(DIR))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|error| format!("reading {} failed: {error}", path.display()).into())
}

fn buildifier(dir: &Path, name: &str) -> Result<Vec<u8>> {
    let buildifier = tools::fetched(tools::BUILDIFIER)?;
    let stripped = dir.join(format!(".{name}.stripped.{}", std::process::id()));
    let mut rustc = process::command("rustc", Environment::Inherited);
    rustc.current_dir(root()).args(["--print", "target-libdir"]);
    let libdir = crate::read(&mut rustc, STEP_TIMEOUT)?;
    let Some(libdir) = Path::new(&libdir).parent() else {
        return Err(format!("rustc's target-libdir {libdir} has no parent: expected one").into());
    };
    let mut strip = process::command(libdir.join("bin/rust-objcopy"), Environment::Inherited);
    strip.arg("--strip-debug").arg(&buildifier).arg(&stripped);
    let read = ran(&mut strip, step(STEP_TIMEOUT)).and_then(|_| {
        fs::read(&stripped)
            .map_err(|error| format!("reading {} failed: {error}", stripped.display()).into())
    });
    let _ = fs::remove_file(&stripped);
    read
}

fn statically_linked(bytes: &[u8]) -> std::result::Result<(), String> {
    let not_elf = || "isn't a 64-bit ELF executable".to_owned();
    if !bytes.starts_with(b"\x7fELF\x02") {
        return Err(not_elf());
    }
    let number = |at: u64, length: usize| {
        let at = usize::try_from(at).ok()?;
        bytes.get(at..at.checked_add(length)?)
    };
    let u16_at = |at| Some(u16::from_le_bytes(number(at, 2)?.try_into().ok()?));
    let offset = number(32, 8).and_then(|it| Some(u64::from_le_bytes(it.try_into().ok()?)));
    let (Some(offset), Some(size), Some(count)) = (offset, u16_at(54), u16_at(56)) else {
        return Err(not_elf());
    };
    for index in 0..u64::from(count) {
        let at = offset.saturating_add(index * u64::from(size));
        let kind = number(at, 4).and_then(|it| Some(u32::from_le_bytes(it.try_into().ok()?)));
        match kind {
            None => return Err(not_elf()),
            Some(PT_INTERP) => {
                return Err(
                    "is linked dynamically, and a sandbox runs only a static one".to_owned(),
                );
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn place(dirs: &[PathBuf], name: &str, bytes: &[u8]) -> Result<()> {
    for dir in dirs {
        let to = dir.join(name);
        let mode = 0o755;
        let there = fs::metadata(&to)
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o7777 == mode)
            && fs::read(&to).is_ok_and(|there| there == bytes);
        if there {
            continue;
        }
        tools::replace(&to, |made| {
            fs::write(made, bytes)?;
            fs::set_permissions(made, Permissions::from_mode(mode))
        })?;
    }
    Ok(())
}
