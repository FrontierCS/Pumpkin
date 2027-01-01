#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use provider::{RunTag, SandboxId, Sweep as _, UnixTime};
use provider_programs::{Executable, Program, Recorded, SandboxClass, Users};
use schema::ir::{CompanionName, Name, User};
use serde_json::{Map, json};
use test_support::TestDir;

fn program(dir: &TestDir, answer: &str) -> Program {
    let path = dir.path().join("program");
    fs::write(&path, format!("#!/bin/sh\n{answer}\n")).unwrap();
    let sha256 = Executable::Path(path.clone()).kept(dir.path()).unwrap();
    // A run goes on by its own copy.
    fs::remove_file(path).unwrap();
    let recorded = Recorded {
        name: "program".to_owned(),
        sha256,
        environment: BTreeSet::new(),
        settings: Map::new(),
        files: BTreeMap::new(),
    };
    recorded.program(dir.path()).unwrap()
}

const FOUND_NOTHING: &str = r#"echo '{"found":null}'"#;

#[test]
fn a_program_for_another_version_of_the_calls_is_refused() {
    let dir = TestDir::new();
    let offers = json!({ "cpu_millis": 1, "memory_bytes": 1, "startup_seconds": 60 });
    let class: SandboxClass = serde_json::from_value(offers).unwrap();
    let user: User = serde_json::from_value(json!({ "uid": 1000, "gid": 1000 })).unwrap();
    let users = Users {
        main: user,
        companions: vec![(CompanionName::try_from("db".to_owned()).unwrap(), user)],
    };
    let classes = [(&Name::from_static("small"), &class, &users)];
    let image = "roles@sha256:0".to_owned().into();
    let check = |answer: &str| program(&dir, answer).check(&classes, &image, UnixTime::EPOCH);
    let known = |answer: &str| {
        check(&format!(
            "case $1 in check) {answer};; *) {FOUND_NOTHING};; esac"
        ))
    };
    known(r#"echo '{"version":1}'"#).unwrap();
    for (answer, says) in [
        (r#"echo '{"version":2}'"#, "for version 2"),
        (FOUND_NOTHING, "which version"),
        ("true", "which version"),
    ] {
        assert!(known(answer).unwrap_err().contains(says), "{answer}");
    }
    let alone = r#"case $2 in *'"name":"db"'*) echo "one container" >&2; exit 1;; esac"#;
    assert!(check(alone).unwrap_err().contains("one container"));
}

#[test]
fn a_program_is_named_in_one_of_three_ways() {
    let named = |program: &str| {
        serde_json::from_value::<Executable>(json!(program)).map(|program| json!(program))
    };
    let sha256 = "0f".repeat(32);
    let fetched = format!("https://cloud.example/cloud {sha256}");
    for right in [
        "/opt/cloud",
        "./cloud",
        "~/cloud",
        "pumpkin-docker",
        &fetched,
    ] {
        assert_eq!(named(right).unwrap(), right);
    }
    let plain = format!("http://cloud.example/cloud {sha256}");
    let unchecked = "https://cloud.example/cloud not-a-sha256";
    for wrong in [
        "cloud",
        &plain,
        "https://cloud.example/cloud",
        unchecked,
        "/opt/cloud/",
        &format!("https://cloud.example/ {sha256}"),
    ] {
        named(wrong).unwrap_err();
    }
}

#[test]
fn an_answer_that_says_nothing_of_the_sandbox_fails_its_delete() {
    let dir = TestDir::new();
    let run = RunTag::try_from("20261228-000000-00000001".to_owned()).unwrap();
    let id = SandboxId::from(format!("{run}.agent-0"));
    for (answer, gone) in [
        (FOUND_NOTHING, true),
        ("echo '{}'", false),
        (r#"echo '{"fuond":"Up"}'"#, false),
    ] {
        let mut each = |_: &_, went: Result<_, _>| assert_eq!(went.is_ok(), gone, "{answer}");
        let ids = std::slice::from_ref(&id);
        program(&dir, answer).delete(&run, ids, &|_, _| {}, &mut each);
    }
}

#[test]
fn a_delete_that_takes_long_holds_up_no_other() {
    let dir = TestDir::new();
    let run = RunTag::try_from("20261228-000000-00000001".to_owned()).unwrap();
    let ids = (0..40).map(|index| SandboxId::from(format!("{run}.agent-{index}")));
    let ids: Vec<SandboxId> = ids.collect();
    let last = dir.path().join("last");
    let last = last.display();
    let answer = format!(
        "case $2 in\n*agent-0\\\"*) until [ -e {last} ]; do sleep 0.01; done;;\n\
         *agent-39\\\"*) touch {last};;\nesac\n{FOUND_NOTHING}"
    );
    let mut gone = Vec::new();
    let mut each = |id: &SandboxId, went: Result<_, _>| {
        went.unwrap();
        gone.push(id.clone());
    };
    program(&dir, &answer).delete(&run, &ids, &|_, _| {}, &mut each);
    gone.sort_by_key(|id| ids.iter().position(|it| it == id));
    assert_eq!(gone, ids);
}
