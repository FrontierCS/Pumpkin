#![expect(
    clippy::print_stdout,
    reason = "a build script speaks to cargo on its standard output"
)]

mod files;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::{env, fs};

use files::{FILES, File, Source};

const BUILT: &str = "PUMPKIN_EMBEDDED";

fn main() {
    println!("cargo::rerun-if-env-changed={BUILT}");
    if let Err(error) = written() {
        println!("cargo::error={error}");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "cargo speaks to a build script by variables"
)]
fn written() -> Result<(), String> {
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("cargo set no OUT_DIR")?);
    let manifest = env::var_os("CARGO_MANIFEST_DIR").ok_or("cargo set no CARGO_MANIFEST_DIR")?;
    let helper = Path::new(&manifest).join("../../providers/modal/helper");
    let profile = env::var_os("PROFILE").ok_or("cargo set no PROFILE")?;
    let Some(built) = env::var_os(BUILT).map(|dir| PathBuf::from(dir).join(profile)) else {
        println!(
            "cargo::warning={BUILT} is unset, which `.cargo/config.toml` sets: this \
             `pumpkin` lacks the files it embeds, and says so where it would use them"
        );
        return replaced(&out.join("embedded.rs"), code(None).as_bytes());
    };
    let mut contents = Vec::new();
    let mut missing = Vec::new();
    for file in &FILES {
        let path = file.path(&built, &helper);
        if let Source::ModalHelper = file.source {
            println!("cargo::rerun-if-changed={}", path.display());
        }
        match fs::read(&path) {
            Ok(bytes) => contents.push((file, bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => missing.push(file.name),
            Err(error) => return Err(format!("{} can't be read: {error}", path.display())),
        }
    }
    let digest = if missing.is_empty() {
        for (file, bytes) in &contents {
            let path = file.path(&built, &helper);
            println!("cargo::rerun-if-changed={}", path.display());
            replaced(&out.join(file.name), bytes)?;
        }
        let named: Vec<(&str, u32, &[u8])> = (contents.iter())
            .map(|(file, bytes)| (file.name, file.mode, bytes.as_slice()))
            .collect();
        Some(files::digest(&named))
    } else {
        fs::create_dir_all(&built).map_err(|error| format!("{}: {error}", built.display()))?;
        println!("cargo::rerun-if-changed={}", built.display());
        println!(
            "cargo::warning={} lacks {}: this `pumpkin` lacks the files it embeds, and says so \
             where it would use them: build them with `cargo xtask embed`, or `cargo xtask embed \
             --release` for a release build, which `cargo xtask build`, `test` and `ci` run first",
            built.display(),
            missing.join(", ")
        );
        None
    };
    replaced(&out.join("embedded.rs"), code(digest.as_deref()).as_bytes())
}

fn replaced(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if fs::read(path).is_ok_and(|there| there == bytes) {
        return Ok(());
    }
    fs::write(path, bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn code(digest: Option<&str>) -> String {
    let arms = |value: &dyn Fn(&File) -> String| -> String {
        let mut by_value = BTreeMap::<String, Vec<String>>::new();
        for file in &FILES {
            let variant = format!("Self::{}", file.variant);
            by_value.entry(value(file)).or_default().push(variant);
        }
        let arms: Vec<String> = (by_value.into_iter())
            .map(|(value, variants)| format!("{} => {value},", variants.join(" | ")))
            .collect();
        arms.join(" ")
    };
    let names = arms(&|file| format!("{:?}", file.name));
    let modes = arms(&|file| format!("0o{:o}", file.mode));
    let bytes = match digest {
        Some(_) => arms(&|file| {
            format!(
                "include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{}\"))",
                file.name
            )
        }),
        None => arms(&|_| "&[]".to_owned()),
    };
    let variants: Vec<&str> = FILES.iter().map(|file| file.variant).collect();
    let all: Vec<String> = (variants.iter())
        .map(|variant| format!("Self::{variant}"))
        .collect();
    let all = all.join(", ");
    format!(
        "#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n\
         pub enum Embedded {{ {} }}\n\
         impl Embedded {{\n\
         const ALL: [Self; {}] = [{all}];\n\
         const fn name(self) -> &'static str {{ match self {{ {names} }} }}\n\
         const fn mode(self) -> u32 {{ match self {{ {modes} }} }}\n\
         const fn bytes(self) -> &'static [u8] {{ match self {{ {bytes} }} }}\n\
         }}\n\
         const DIGEST: Option<&str> = {digest:?};\n",
        variants.join(", "),
        variants.len(),
    )
}
