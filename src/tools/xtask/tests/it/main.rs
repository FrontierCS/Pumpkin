#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

use std::error::Error;
use std::fs;
use std::path::Path;

mod aws_certificates;
mod doc_examples;
mod entry;
mod keys;
mod live;
#[expect(dead_code, reason = "the tests use a part of it")]
#[path = "../../src/repo.rs"]
mod repo;
#[expect(dead_code, reason = "the tests use a part of it")]
#[path = "../../src/tidy.rs"]
mod tidy;
#[path = "../../src/wait.rs"]
mod wait;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
