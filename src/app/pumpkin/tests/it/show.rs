use std::process::Command;

use serde_json::{Value, json};

use super::view::{SERVED_ENDED, SERVED_LIVE, Served, write_served};
use super::{Scratch, write_record};

fn printed(mut show: Command) -> String {
    let output = show.output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn prints_what_the_page_reads() {
    let scratch = Scratch::new();
    let _driver = write_served(&scratch);
    let served = Served::start(&scratch);
    let page = |id: &str| -> Value {
        let (status, body) = served.ask("GET", &format!("/api/runs/{id}"), &[]);
        assert_eq!(status, "HTTP/1.1 200 OK", "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let show = |args: &[&str]| {
        let args = [&["show", "--runs", "runs"], args].concat();
        printed(scratch.pumpkin(&args))
    };
    let run = page(SERVED_ENDED);
    let by_random_digits = show(&["--json", "0000000a"]);
    assert_eq!(
        serde_json::from_str::<Value>(&by_random_digits).unwrap(),
        run
    );
    let text = show(&[SERVED_ENDED]);
    let summary = run["summary"].as_str().unwrap().trim_end();
    for said in [
        run["verdict"].as_str().unwrap(),
        &summary.replace('\n', "\n  "),
        run["again"]["command"].as_str().unwrap(),
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    let text = show(&[SERVED_LIVE]);
    let cancel = page(SERVED_LIVE)["cancel"]["command"].clone();
    assert!(text.contains(cancel.as_str().unwrap()), "{text}");
}

#[test]
fn says_what_it_cannot_show() {
    let scratch = Scratch::new();
    scratch.write("runs/.keep", "");
    let mut show = scratch.pumpkin(&["show", "--runs", "runs", "nothing"]);
    let output = show.output().unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("no run in runs matches `nothing`"), "{said}");
}

#[test]
fn escapes_what_a_terminal_would_obey() {
    let scratch = Scratch::new();
    let id = "20261110-160000-00000032";
    let reason = "\u{1b}[2J \u{9b}2J\nRun again: rm -r ~";
    let failed = json!({ "state": "failed", "reason": reason });
    write_record(&scratch, id, true, Some(failed));
    let args = ["--arg", "text=a\nb", "task.star"];
    let made = json!({ "record_version": "pumpkin.record/v1", "args": args });
    scratch.write(&format!("runs/{id}/record.json"), &made);
    let show = ["show", "--runs", "runs", id];
    let text = printed(scratch.pumpkin(&show));
    assert!(!text.contains("\nRun again: rm"), "{text}");
    assert!(text.contains("run --arg 'text=a\nb' task.star"), "{text}");
    let on_a_terminal = |args: &str| {
        let pumpkin = format!(".pumpkin/bin/pumpkin {} {args}", show.join(" "));
        printed(scratch.program("script", &["--quiet", "--command", &pumpkin, "/dev/null"]))
    };
    let json = on_a_terminal("--json");
    let run: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(run["failure"]["reason"], reason);
    for shown in [text, on_a_terminal(""), json] {
        assert!(shown.contains("2J"), "{shown:?}");
        assert!(!shown.contains(['\u{1b}', '\u{9b}']), "{shown:?}");
    }
}
