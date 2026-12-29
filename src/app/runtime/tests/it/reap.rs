//! Reaping runs from their records and what the provider still holds.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use expect_test::expect;
use provider::{Each, Found, Listed, RunTag, SandboxId, Sweep, Tell};
use runtime::{Reaped, Record};
use schema::ir::Name;
use serde_json::{Value, json};
use test_support::TestDir;

use crate::run::{PROVIDER, begin_record, compact};
use crate::sim::Sim;

/// A lost run, whose agent's sandbox and a lease's ended by themselves.
const ENDED: &str = "20261108-121200-0a00000d";

/// A run that finished, of a build whose verdicts this one doesn't read, whose agent's sandbox
/// ended by itself.
const OLDER_ENDED: &str = "20261108-121300-0a00000f";

/// The simulated provider's sweep, which notes the ids that each delete names.
struct Noting {
    sim: Sim,
    deletes: RefCell<Vec<String>>,
}

impl Noting {
    fn new() -> Self {
        Self {
            sim: Sim::new(),
            deletes: RefCell::default(),
        }
    }
}

impl Sweep for Noting {
    fn delete(&self, run: &RunTag, ids: &[SandboxId], tell: &Tell<'_>, each: &mut Each<'_>) {
        let named: Vec<&str> = ids.iter().map(SandboxId::as_str).collect();
        self.deletes.borrow_mut().push(named.join(", "));
        self.sim.delete(run, ids, tell, each);
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        self.sim.list(run)
    }
}

#[expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
fn lost_run(runs: &TestDir, ids: &[&str]) -> Record {
    let dir = runs.path().join(ENDED);
    begin_record(&dir);
    fs::write(dir.join("driver.pid"), "4242\n").unwrap();
    fs::create_dir(dir.join("sockets")).unwrap();
    for (index, id) in ids.iter().enumerate() {
        let job = dir.join("jobs").join(index.to_string());
        fs::create_dir_all(&job).unwrap();
        let held = json!({"provider": PROVIDER, "id": id});
        fs::write(job.join("sandbox.json"), held.to_string()).unwrap();
    }
    Record::open(&dir).unwrap()
}

#[test]
fn a_malformed_sandbox_record_prevents_cleanup() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a", "b"]);
    fs::write(record.dir().join("jobs/1/sandbox.json"), "{}").unwrap();
    let name = Name::from_static(PROVIDER);
    let provider = Noting::new();
    let blocked = record.dir().join(".outcome.json.partial");
    fs::create_dir(&blocked).unwrap();
    let error = record.reap(&[(&name, &provider)]).unwrap_err();
    assert!(
        error.contains(".outcome.json.partial") && error.contains("names no provider and id"),
        "{error}"
    );
    fs::remove_dir(blocked).unwrap();
    let error = record.reap(&[(&name, &provider)]).unwrap_err();
    assert!(error.contains("names no provider and id"), "{error}");
    assert!(record.dir().join("outcome.json").is_file());
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert!(record.dir().join("sockets").is_dir());
}

#[test]
fn a_malformed_provider_report_prevents_cleanup() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a"]);
    let name = Name::from_static(PROVIDER);
    let provider = Noting::new();
    let report = record.dir().join("provider.json");
    for invalid in [
        json!({"providers": {PROVIDER: {}}}),
        json!({"providers": {PROVIDER: [null]}}),
        json!([{PROVIDER: {"report": null}}]),
    ] {
        fs::write(&report, invalid.to_string()).unwrap();
        let error = record.reap(&[(&name, &provider)]).unwrap_err();
        assert!(error.contains("provider.json"), "{error}");
        assert_eq!(provider.deletes.take(), Vec::<String>::new());
    }
    fs::remove_file(report).unwrap();
    let error = record.reap(&[]).unwrap_err();
    assert!(error.contains(PROVIDER), "{error}");
    assert!(record.dir().join("sockets").is_dir());
}

#[test]
fn a_sandbox_whose_start_may_go_on_stays_to_be_reaped() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a"]);
    let name = Name::from_static(PROVIDER);
    let provider = Noting::new();
    for (until, gone) in [(u64::MAX, false), (1, true)] {
        let until = until.to_string();
        let held = json!({"provider": PROVIDER, "id": "a", "starting_until_unix_ns": until});
        let job = record.dir().join("jobs/0/sandbox.json");
        fs::write(job, held.to_string()).unwrap();
        let reaped = record.reap(&[(&name, &provider)]).unwrap();
        assert_eq!(reaped.failed.is_none(), gone, "{:?}", reaped.failed);
        assert_eq!(provider.deletes.take(), ["a"]);
    }
}

#[test]
fn an_unreached_provider_can_still_hold_an_unrecorded_sandbox() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &[]);
    let reports = json!({"providers": {PROVIDER: {"report": null}}});
    fs::write(record.dir().join("provider.json"), reports.to_string()).unwrap();
    let result = record.reap(&[]).unwrap();
    assert!(result.failed.is_none() && result.sockets.is_none());
    assert!(record.dir().join("sockets").is_dir());
}

#[test]
fn a_failed_outcome_write_still_records_deletions() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a"]);
    let dir = record.dir();
    let blocked = dir.join(".outcome.json.partial");
    fs::create_dir(&blocked).unwrap();
    let name = Name::from_static(PROVIDER);
    let provider = Noting::new();
    let reap = || record.reap(&[(&name, &provider)]);
    let receipts = dir.join(".reaps.jsonl.partial");
    fs::create_dir(&receipts).unwrap();
    let error = reap().unwrap_err();
    assert!(
        error.contains(".outcome.json.partial") && error.contains(".reaps.jsonl.partial"),
        "{error}"
    );
    assert_eq!(provider.deletes.take(), ["a"]);
    assert!(!dir.join("reaps.jsonl").exists());
    fs::remove_dir(receipts).unwrap();
    assert!(reap().unwrap_err().contains(".outcome.json.partial"));
    assert_eq!(provider.deletes.take(), ["a"]);
    assert!(!dir.join("outcome.json").exists());
    assert!(dir.join("sockets").is_dir());
    let receipt: Value =
        serde_json::from_slice(&fs::read(dir.join("reaps.jsonl")).unwrap()).unwrap();
    assert_eq!(receipt["id"], "a");
    assert_eq!(receipt["reaped"], "removed");
    fs::remove_dir(blocked).unwrap();
    let retry = reap().unwrap();
    assert!(retry.lost && retry.failed.is_none());
    assert_eq!(retry.sockets, Some(dir.join("sockets")));
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert!(dir.join("outcome.json").is_file());
}

struct Inventory {
    live: RefCell<Vec<SandboxId>>,
    list_down: Cell<bool>,
    blocked: Cell<Option<&'static str>>,
}

impl Sweep for Inventory {
    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        assert_eq!(run.as_str(), ENDED);
        if self.list_down.get() {
            return Err("list unavailable".into());
        }
        Ok(self
            .live
            .borrow()
            .iter()
            .map(|id| Listed {
                id: id.clone(),
                ended: false,
            })
            .collect())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId], _tell: &Tell<'_>, each: &mut Each<'_>) {
        assert_eq!(run.as_str(), ENDED);
        for id in ids {
            if self.blocked.get() == Some(id.as_str()) {
                each(id, Err("delete unavailable".into()));
            } else {
                self.live.borrow_mut().retain(|held| held != id);
                each(id, Ok(Found::Unsaid));
            }
        }
    }
}

#[test]
fn failed_listing_still_releases_known_sandboxes_and_retries_the_rest() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a", "b"]);
    let dir = record.dir();
    let name = Name::from_static(PROVIDER);
    let reports = json!({"providers": {PROVIDER: {"report": null}}});
    fs::write(dir.join("provider.json"), reports.to_string()).unwrap();
    let outcome = dir.join("outcome.json");
    fs::write(&outcome, r#"{"state":"finished"}"#).unwrap();
    let [a, b, late] = ["a", "b", "late"].map(|id| SandboxId::from(id.to_owned()));
    let provider = Inventory {
        live: RefCell::new(vec![a, b.clone(), late.clone()]),
        list_down: Cell::new(true),
        blocked: Cell::new(Some("b")),
    };
    let reap = || record.reap(&[(&name, &provider)]);
    let first = reap().unwrap();
    assert_eq!(*provider.live.borrow(), [b, late.clone()]);
    let failed = first.failed.unwrap();
    assert!(
        failed.contains("list unavailable") && failed.contains("delete unavailable"),
        "{failed}"
    );
    assert!(first.sandboxes.is_empty() && first.ended.is_empty());
    assert!(first.sockets.is_none() && dir.join("sockets").is_dir());
    assert!(record.reap(&[]).unwrap().sockets.is_none());
    assert!(dir.join("sockets").is_dir());
    provider.blocked.set(None);
    let second = reap().unwrap();
    assert_eq!(*provider.live.borrow(), std::slice::from_ref(&late));
    assert!(second.failed.unwrap().contains("list unavailable"));
    assert!(second.sandboxes.is_empty() && second.ended.is_empty());
    assert!(second.sockets.is_none() && dir.join("sockets").is_dir());
    assert!(!dir.join("reaps.jsonl").exists());
    assert!(Record::remove(dir, || Ok(true), |_| ()).unwrap().is_none());
    assert!(record.reap(&[]).unwrap().sockets.is_none());
    assert!(dir.join("sockets").is_dir());
    provider.list_down.set(false);
    let last = reap().unwrap();
    assert!(last.failed.is_none());
    assert_eq!(
        last.ended
            .iter()
            .map(|(_, id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(last.sandboxes, [(name.clone(), vec![late])]);
    assert!(provider.live.borrow().is_empty());
    assert_eq!(last.sockets, Some(dir.join("sockets")));
    let receipts = fs::read_to_string(dir.join("reaps.jsonl")).unwrap();
    let ids: Vec<Value> = receipts
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids, ["late", "a", "b"]);
}

#[expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(at) = dirs.pop() {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                files.insert(path.strip_prefix(dir).unwrap().to_owned(), bytes);
            }
        }
    }
    files
}

// A sandbox that its provider lists no more may have left what only its delete removes.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the records and what each reap left of them"
)]
fn reaps_ended() {
    let runs = TestDir::new();
    let older = json!({ "state": "finished", "verdict": { "kind": "graded" } });
    let records = [
        (
            ENDED,
            None,
            &[("agents/solver", "a"), ("leases/0", "b")][..],
        ),
        (OLDER_ENDED, Some(older), &[("agents/solver", "d")]),
    ];
    for (id, outcome, sandboxes) in records {
        let dir = runs.path().join(id);
        begin_record(&dir);
        fs::write(dir.join("driver.pid"), "4242\n").unwrap();
        if let Some(outcome) = outcome {
            fs::write(dir.join("outcome.json"), outcome.to_string()).unwrap();
        }
        for (sandbox, id) in sandboxes {
            let held = json!({ "provider": PROVIDER, "id": id, "report": {} });
            fs::create_dir_all(dir.join(sandbox)).unwrap();
            fs::write(dir.join(sandbox).join("sandbox.json"), held.to_string()).unwrap();
        }
    }
    let name = Name::try_from(PROVIDER.to_owned()).unwrap();
    let noting = Noting::new();
    let mut lines = Vec::new();
    let mut written = BTreeSet::new();
    for reap in ["first", "second"] {
        for id in [ENDED, OLDER_ENDED] {
            let before = files(&runs.path().join(id));
            let record = Record::open(&runs.path().join(id)).unwrap();
            let Reaped {
                sandboxes,
                ended,
                sockets,
                lost,
                failed,
            } = record.reap(&[(&name, &noting)]).unwrap();
            let after = files(&runs.path().join(id));
            let changed = after
                .iter()
                .filter(|(path, bytes)| before.get(*path) != Some(*bytes));
            written.extend(changed.map(|(path, _)| path.clone()));
            assert!(
                sandboxes == [(name.clone(), Vec::new())] && sockets.is_none() && failed.is_none()
            );
            let ended: Vec<&str> = ended.iter().map(|(_, id, _)| id.as_str()).collect();
            let deletes = noting.deletes.take();
            lines.push(format!(
                "the {reap} reap of {id}: ended {ended:?}; lost: {lost}; deletes: {deletes:?}"
            ));
        }
    }
    // A copy's acknowledgment names only these files, so a reap must write no other.
    let mutable = ["reaps.jsonl", "outcome.json"].map(PathBuf::from);
    assert_eq!(written, BTreeSet::from(mutable));
    for id in [ENDED, OLDER_ENDED] {
        let dir = runs.path().join(id);
        let reaps = fs::read_to_string(dir.join("reaps.jsonl")).unwrap();
        let reaps = reaps.lines().map(|line| {
            let mut line: Value = serde_json::from_str(line).unwrap();
            line["at_ns"] = "<at>".into();
            format!("\n  {line}")
        });
        let outcome = fs::read_to_string(dir.join("outcome.json")).unwrap();
        lines.push(format!(
            "{id}: outcome.json: {}; reaps.jsonl:{}",
            compact(&outcome),
            reaps.collect::<String>()
        ));
    }
    expect![[r#"
        the first reap of 20261108-121200-0a00000d: ended ["a", "b"]; lost: true; deletes: ["a, b"]
        the first reap of 20261108-121300-0a00000f: ended ["d"]; lost: false; deletes: ["d"]
        the second reap of 20261108-121200-0a00000d: ended []; lost: false; deletes: []
        the second reap of 20261108-121300-0a00000f: ended []; lost: false; deletes: []
        20261108-121200-0a00000d: outcome.json: {"reason":"its driver ended without an outcome","state":"failed"}; reaps.jsonl:
          {"at_ns":"<at>","id":"a","provider":"simulated","reaped":"removed"}
          {"at_ns":"<at>","id":"b","provider":"simulated","reaped":"removed"}
        20261108-121300-0a00000f: outcome.json: {"state":"finished","verdict":{"kind":"graded"}}; reaps.jsonl:
          {"at_ns":"<at>","id":"d","provider":"simulated","reaped":"removed"}"#]]
    .assert_eq(&lines.join("\n"));
}

#[test]
fn pruning_waits_for_the_recorded_sandbox_to_be_reaped() {
    let runs = TestDir::new();
    let dir = runs.path().join(OLDER_ENDED);
    begin_record(&dir);
    fs::write(dir.join("driver.pid"), "4242\n").unwrap();
    fs::write(
        dir.join("outcome.json"),
        r#"{"state":"finished","verdict":{"kind":"graded"}}"#,
    )
    .unwrap();
    let place = dir.join("agents/solver");
    fs::create_dir_all(&place).unwrap();
    fs::write(
        place.join("sandbox.json"),
        json!({"provider": PROVIDER, "id": "box", "delete": {"state": "failed"}}).to_string(),
    )
    .unwrap();
    let reaps = dir.join("reaps.jsonl");
    fs::write(
        &reaps,
        json!({"provider":"other","id":"box","reaped":"removed"}).to_string() + "\n",
    )
    .unwrap();
    assert!(Record::remove(&dir, || Ok(true), |_| ()).unwrap().is_none());
    let name = Name::try_from(PROVIDER.to_owned()).unwrap();
    let record = Record::open(&dir).unwrap();
    let reaped = record.reap(&[(&name, &Sim::new())]).unwrap();
    assert!(reaped.failed.is_none());
    // A copy that isn't current keeps the record.
    assert!(
        Record::remove(&dir, || Ok(false), |_| ())
            .unwrap()
            .is_none()
    );
    let unread = Record::remove(&dir, || Err("unread".to_owned()), |_| ());
    assert_eq!(unread.unwrap_err(), "unread");
    assert!(Record::remove(&dir, || Ok(true), |_| ()).unwrap().is_some());
    assert!(!dir.exists());
}

#[test]
fn pruning_interprets_only_v1_sandbox_receipts() {
    let runs = TestDir::new();
    let dir = runs.path().join(ENDED);
    for version in [Some("pumpkin.record/v1"), Some("another format"), None] {
        fs::create_dir_all(dir.join("jobs/0")).unwrap();
        let path = dir.join("record.json");
        if let Some(version) = version {
            fs::write(&path, json!({"record_version":version}).to_string()).unwrap();
        }
        fs::write(dir.join("driver.pid"), "4242\n").unwrap();
        fs::write(
            dir.join("jobs/0/sandbox.json"),
            r#"{"delete":{"state":"deleted"}}"#,
        )
        .unwrap();
        let removed = Record::remove(&dir, || Ok(true), |_| ());
        if version == Some("pumpkin.record/v1") {
            assert!(removed.unwrap_err().contains("names no provider and id"));
            assert!(dir.join("jobs/0/sandbox.json").exists());
        } else {
            assert!(removed.unwrap().is_some());
            assert!(!dir.exists());
        }
    }
}
