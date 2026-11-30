//! The examples in the guides, run as the guides show them.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use expect_test::expect;
use lang::{BodyKind, Bounds};
use serde_json::json;

fn guide(name: &str) -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    fs::read_to_string(dir.join(name)).unwrap()
}

fn rows<'a>(guide: &'a str, first_heading: &str) -> impl Iterator<Item = &'a str> {
    let mut lines = guide.lines();
    lines
        .find(|line| {
            line.split('|')
                .nth(1)
                .is_some_and(|cell| cell.trim() == first_heading)
        })
        .unwrap_or_else(|| panic!("no table headed {first_heading}"));
    assert!(lines.next().unwrap().starts_with("| -"));
    lines.take_while(|line| line.starts_with('|'))
}

#[test]
fn guide_expressions() {
    let guide = guide("language.md");
    let mut body = String::from("def example(run, payload):\n");
    let mut examples = rows(&guide, "Expressions").peekable();
    assert!(examples.peek().is_some());
    for row in examples {
        let [_, example, _, value, _] = row.split('`').collect::<Vec<_>>()[..] else {
            panic!("give an example and its value in code spans: {row}")
        };
        let example = example.replace(r"\|", "|");
        writeln!(
            body,
            "    if json.encode({example}) != json.encode({value}):\n        fail({example:?})"
        )
        .unwrap();
    }
    body.push_str("    return {}\n");
    let result = run_body("example", BodyKind::Now, &body);
    assert_eq!(result, "returns");
}

fn run_body(name: &str, kind: BodyKind, source: &str) -> String {
    crate::body::shown(Bounds::WORKFLOW, name, kind, json!({}), json!({}), source)
}

#[test]
fn guide_body_methods() {
    let guide = guide("workflows.md");
    // The language guide's table of handles, which `language_reference` keeps equal to the
    // interpreter's, names each method.
    let handles = guide::read_snapshot("docs/language.md", "handles");
    let mut methods = BTreeSet::new();
    for row in rows(&handles, "Handle") {
        let mut spans = row.split('`').skip(1).step_by(2);
        let handle = spans.next().unwrap().to_ascii_lowercase();
        methods.extend(spans.map(|name| format!("{handle}.{name}")));
    }
    let mut job = String::from("def job(target: Target, payload: Payload):\n");
    let mut callback = String::from("def compile_source(runner: Runner, source):\n");
    let mut now = String::from("def now(run: Run, payload: Payload):\n");
    for row in rows(&guide, "Example call") {
        let call = row.split('`').nth(1).unwrap();
        let (method, _) = call.split_once('(').unwrap();
        assert!(
            methods.remove(method),
            "unknown or repeated method in {row}"
        );
        let body = match method.split_once('.').unwrap().0 {
            "target" => &mut job,
            "runner" => &mut callback,
            "run" => &mut now,
            other => panic!("no body for the guide's {other} handle"),
        };
        writeln!(body, "    {call}").unwrap();
    }
    assert!(
        methods.is_empty(),
        "add a call to the guide for {methods:?}"
    );
    let bodies = [callback, job, now].join("    return {}\n") + "    return {}\n";
    let job = run_body("job", BodyKind::Job, &bodies);
    let now = run_body("now", BodyKind::Now, &bodies);
    assert!(job.ends_with("returns"), "{job}");
    assert!(now.ends_with("returns"), "{now}");
    expect![[r#"
        put payload 0 at /task/input
        run /opt/check []
        capture wc with stdin Some(0)
        get /pumpkin/out/result.json
        cpp open
        cpp 4 put /source at builder:/work/src
        cpp 4 run builder:compile with timeout Some(30)
        cpp 4 get builder:/work/result at /out
        cpp close 4
        returns"#]]
    .assert_eq(&job);
    expect![[r#"
        set the submission
        end the work
        returns"#]]
    .assert_eq(&now);
}
