//! Snapshot blocks, which show a test's expected output.

#![expect(
    clippy::panic,
    clippy::missing_panics_doc,
    reason = "a test helper fails the test that calls it"
)]

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::markdown;

/// The text published as this snapshot, including its final newline.
fn snapshot_body(text: &str, name: &str) -> Result<Range<usize>, String> {
    let region = snapshot_region(text, name)?;
    if region.missing_ignore.is_some() {
        return Err(format!(
            "snapshot `{name}` is missing its prettier-ignore directive"
        ));
    }
    Ok(region.body)
}

fn snapshot_region(text: &str, name: &str) -> Result<markdown::Region, String> {
    markdown::blocks(text)?
        .into_iter()
        .find(|block| block.kind == markdown::Kind::Snapshot && block.name == name)
        .map(|block| block.region)
        .ok_or_else(|| format!("missing snapshot `{name}`"))
}

fn replace_snapshot(text: &mut String, name: &str, actual: &str) -> Result<(), String> {
    let region = snapshot_region(text, name)?;
    if region.missing_ignore.is_some() || &text[region.body.clone()] != actual {
        region.replace(text, actual);
        if &text[snapshot_body(text, name)?] != actual {
            return Err(format!("output does not fit inside snapshot `{name}`"));
        }
    }
    Ok(())
}

fn guide_path(guide: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join(guide)
}

/// Reads the named snapshot from the guide at this repository-relative path.
#[track_caller]
pub fn read_snapshot(guide: &str, name: &str) -> String {
    let text =
        fs::read_to_string(guide_path(guide)).unwrap_or_else(|error| panic!("{guide}: {error}"));
    let range = snapshot_body(&text, name).unwrap_or_else(|error| panic!("{guide}: {error}"));
    text[range].to_owned()
}

/// Compares test output with the named snapshot in the guide. With `UPDATE_EXPECT` set, refills it.
#[track_caller]
pub fn assert_snapshot(guide: &str, name: &str, actual: &str) {
    compare(guide, name, actual, "");
}

/// Compares and updates as [`assert_snapshot`] does, for a test that needs containerd and BuildKit.
/// Only the command that a failure suggests differs: it adds `--containerd`, which runs the ignored
/// live tests.
#[track_caller]
pub fn assert_containerd_snapshot(guide: &str, name: &str, actual: &str) {
    compare(guide, name, actual, " --containerd");
}

#[track_caller]
fn compare(guide: &str, name: &str, actual: &str, options: &str) {
    if std::env::var("UPDATE_EXPECT").is_err() {
        let expected = read_snapshot(guide, name);
        assert!(
            expected == actual,
            "{guide}: snapshot `{name}` differs\n--- guide\n{expected}--- output\n{actual}\n{}",
            update_hint(options)
        );
        return;
    }
    crate::edit(&guide_path(guide), |text| {
        let mut updated = text.to_owned();
        replace_snapshot(&mut updated, name, actual)?;
        Ok(updated)
    })
    .unwrap_or_else(|error| panic!("{guide}: snapshot `{name}`: {error}"));
}

fn update_hint(options: &str) -> String {
    let Ok(package) = std::env::var("CARGO_PKG_NAME") else {
        return String::new();
    };
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("");
    format!("To update, run `cargo xtask update snapshots{options} --package {package} {test}`.")
}
