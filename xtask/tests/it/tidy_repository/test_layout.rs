//! The checks of the integration tests' layout: one test binary per package, and no test data
//! beside them.

use std::path::Path;

use super::VENDORED;
use crate::tidy::under_tests;

/// The problems of `paths`: a file under a `tests/` directory that isn't Rust, but for
/// `crates/lang`'s vendored suites and the `.star` fixtures, which are input and not test data.
/// The `.svg` snapshots of `pumpkin`'s styled output, its help, its listing and its refusals, are
/// allowed too, as `cargo xtask update snapshots` writes them.
pub(super) fn test_data(paths: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    for path in paths {
        let file = Path::new(path);
        let extension = file.extension().and_then(|extension| extension.to_str());
        let input = path.starts_with(VENDORED)
            || (path.starts_with("crates/lang/tests/fixtures/") && extension == Some("star"));
        let snapshot = [
            "crates/pumpkin/tests/it/help/",
            "crates/pumpkin/tests/it/ls/",
            "crates/pumpkin/tests/it/run/",
        ]
        .iter()
        .any(|dir| path.starts_with(dir))
            && extension == Some("svg");
        if under_tests(file) && extension != Some("rs") && !input && !snapshot {
            problems.push(format!(
                "{path}: a file that isn't Rust, under a `tests/` directory: make what the test \
                 reads in the test, with Pumpkin's own writer where Pumpkin reads it"
            ));
        }
    }
    problems
}

/// The problems of `paths`: a package with more than one integration test binary, of which cargo
/// builds one of each `tests/*.rs` and each `tests/*/main.rs` beside a `Cargo.toml`.
// Each binary links the package and its dependencies again, as matklad's post says:
// https://matklad.github.io/2021/02/27/delete-cargo-integration-tests.html
pub(super) fn test_binaries(paths: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    let manifests = paths
        .iter()
        .filter(|path| path.rsplit('/').next() == Some("Cargo.toml"));
    for manifest in manifests {
        let dir = manifest.strip_suffix("Cargo.toml").unwrap_or_default();
        let tests: Vec<&str> = (paths.iter())
            .filter_map(|path| path.strip_prefix(dir)?.strip_prefix("tests/"))
            .filter(|test| match test.split_once('/') {
                None => Path::new(test).extension() == Some("rs".as_ref()),
                Some((_, file)) => file == "main.rs",
            })
            .collect();
        if tests.len() > 1 {
            problems.push(format!(
                "{manifest}: the package has {} integration test binaries, `tests/{}`: make each a \
                 module of one, as each links the package and its dependencies again",
                tests.len(),
                tests.join("`, `tests/")
            ));
        }
    }
    problems
}
