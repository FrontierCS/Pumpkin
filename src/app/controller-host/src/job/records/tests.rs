use std::fs::{self, File};
use std::time::{Duration, SystemTime};

use test_support::TestDir;

use super::collect_programs;

/// Without its program, nobody can delete what a run left running.
#[test]
fn a_program_goes_only_if_no_record_names_it_and_no_run_has_just_kept_it() {
    let scratch = TestDir::new();
    let runs = scratch.path().join("runs");
    let dir = runtime::programs(&runs).unwrap();
    let long_ago = SystemTime::now() - Duration::from_hours(24 * 15);
    for (program, kept) in [
        ("unused", long_ago),
        ("named", long_ago),
        ("new", SystemTime::now()),
    ] {
        let file = File::create(dir.join(program)).unwrap();
        file.set_modified(kept).unwrap();
    }
    fs::create_dir(runs.join("20270101-120000-0a000001")).unwrap();
    let named = r#"{"providers":{"gpus":{"report":{"sha256":"sha256:named"}}}}"#;
    fs::write(runs.join("20270101-120000-0a000001/provider.json"), named).unwrap();
    collect_programs(&runs, SystemTime::now()).unwrap();
    let left = ["unused", "named", "new"].map(|program| dir.join(program).exists());
    assert_eq!(left, [false, true, true]);
}
