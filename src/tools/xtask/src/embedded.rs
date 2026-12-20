use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process;

use stdx::process::Environment;

use crate::repo::STEP_TIMEOUT;
use crate::{Result, debug_binary, ran, release_binary, step, tools};

#[expect(dead_code, reason = "xtask builds the files by the list alone")]
#[path = "../../../app/embedded/build/files.rs"]
mod files;

use files::{FILES, File, Source};

const DIR: &str = env!("PUMPKIN_EMBEDDED");

const PT_INTERP: u32 = 3;

pub(crate) fn executables() -> impl Iterator<Item = &'static str> {
    let executable = |file: &&File| !matches!(file.source, Source::ModalHelper);
    FILES.iter().filter(executable).map(|file| file.name)
}

#[derive(Clone, Copy)]
pub(crate) enum Profile {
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

pub(crate) fn build(profile: Profile) -> Result<&'static Path> {
    let dirs: Vec<PathBuf> = (profile.directories().iter())
        .map(|name| Path::new(DIR).join(name))
        .collect();
    for dir in &dirs {
        fs::create_dir_all(dir)
            .map_err(|error| format!("making {} failed: {error}", dir.display()))?;
    }
    for file in &FILES {
        let bytes = match file.source {
            Source::Package => {
                let path = match profile {
                    Profile::Debug => debug_binary(file.name)?,
                    Profile::Release => release_binary(file.name, install::TARGET_TRIPLE)?,
                };
                let bytes = fs::read(&path)
                    .map_err(|error| format!("reading {} failed: {error}", path.display()))?;
                match profile {
                    Profile::Debug => {}
                    Profile::Release => statically_linked(&bytes)
                        .map_err(|wrong| format!("{} {wrong}", path.display()))?,
                }
                bytes
            }
            Source::Buildifier => buildifier(&dirs[0], file.name)?,
            Source::ModalHelper => continue,
        };
        for dir in &dirs {
            place(dir, file.name, &bytes)?;
        }
    }
    Ok(Path::new(DIR))
}

fn buildifier(dir: &Path, name: &str) -> Result<Vec<u8>> {
    let buildifier = tools::fetched(tools::BUILDIFIER)?;
    let stripped = dir.join(format!(".{name}.stripped.{}", process::id()));
    let libdir = tools::rustc(&["--print", "target-libdir"])?;
    let Some(libdir) = Path::new(&libdir).parent() else {
        return Err(format!("rustc's target-libdir {libdir} has no parent: expected one").into());
    };
    let mut strip = stdx::process::command(libdir.join("bin/rust-objcopy"), Environment::Inherited);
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

fn place(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let to = dir.join(name);
    let mode = 0o755;
    let there = fs::metadata(&to)
        .is_ok_and(|metadata| metadata.permissions().mode() & 0o7777 == mode)
        && fs::read(&to).is_ok_and(|there| there == bytes);
    if there {
        return Ok(());
    }
    tools::replace(&to, |made| {
        fs::write(made, bytes)?;
        fs::set_permissions(made, Permissions::from_mode(mode))
    })
}
