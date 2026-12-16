//! Reaping runs from their records and what the provider still holds.

use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::FileExt as _;

use ownership::{Receipt, Snapshot};
use provider::{RunTag, SandboxId, Sweep, Undeleted};
use runtime::{Ending, Record, Stopped};
use schema::ir::Name;
use serde_json::{Value, json};
use test_support::TestDir;

use crate::begin_record;

const PROVIDER: &str = "simulated";
const ENDED: &str = "20261108-121200-0a00000d";

#[derive(Default)]
struct Noting {
    visible: Option<Name>,
    listing: Vec<SandboxId>,
    deletes: RefCell<Vec<String>>,
}

impl Sweep for Noting {
    fn locate(&self, run: &RunTag, launch: &Name) -> Result<SandboxId, String> {
        assert_eq!(run.as_str(), ENDED);
        if self.visible.as_ref() == Some(launch) {
            return Ok("a".to_owned().into());
        }
        Err("launch not visible".into())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        assert_eq!(run.as_str(), ENDED);
        let named: Vec<_> = ids.iter().map(SandboxId::as_str).collect();
        self.deletes.borrow_mut().push(named.join(", "));
        Ok(())
    }

    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        assert_eq!(run.as_str(), ENDED);
        Ok(self.listing.clone())
    }
}

fn created(id: &str) -> Receipt {
    Receipt::Created {
        provider: Name::from_static(PROVIDER),
        id: id.to_owned(),
        delete: None,
    }
}

fn lost_run(runs: &TestDir, ids: &[&str]) -> Record {
    with_claims(runs, ids.iter().map(|id| created(id)))
}

#[expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
fn with_claims(runs: &TestDir, claims: impl IntoIterator<Item = Receipt>) -> Record {
    let dir = runs.path().join(ENDED);
    begin_record(&dir).unwrap();
    fs::write(dir.join("driver.pid"), "4242\n").unwrap();
    fs::create_dir(dir.join("sockets")).unwrap();
    let file = fs::File::options()
        .write(true)
        .open(dir.join(ownership::FILE))
        .unwrap();
    let mut log = ownership::Writer::new(ENDED);
    for (index, receipt) in claims.into_iter().enumerate() {
        log.append(&format!("jobs/{index}"), Some(receipt), |at, bytes| {
            file.write_all_at(bytes, at)
        })
        .unwrap();
    }
    Record::open(&dir).unwrap()
}

#[test]
fn a_malformed_sandbox_record_prevents_cleanup() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a", "b"]);
    let path = record.dir().join(ownership::FILE);
    let mut bytes = fs::read(&path).unwrap();
    bytes[31] ^= 1;
    fs::write(&path, bytes).unwrap();
    let name = Name::from_static(PROVIDER);
    let provider = Noting::default();
    let blocked = record.dir().join(".outcome.json.partial");
    fs::create_dir(&blocked).unwrap();
    let error = record.reap(&[(&name, &provider)]).unwrap_err();
    assert!(
        error.contains(".outcome.json.partial") && error.contains("invalid ownership journal"),
        "{error}"
    );
    fs::remove_dir(blocked).unwrap();
    let error = record.reap(&[(&name, &provider)]).unwrap_err();
    assert!(error.contains("invalid ownership journal"), "{error}");
    assert!(record.dir().join("outcome.json").is_file());
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert!(record.dir().join("sockets").is_dir());
}

#[test]
fn a_malformed_provider_report_prevents_cleanup() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a"]);
    let name = Name::from_static(PROVIDER);
    let provider = Noting::default();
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
fn an_unreached_provider_can_still_hold_an_unrecorded_sandbox() {
    for reached in [false, true] {
        let runs = TestDir::new();
        let record = lost_run(&runs, &[]);
        let dir = record.dir();
        let reports = json!({"providers": {PROVIDER: {"report": null}}});
        fs::write(dir.join("provider.json"), reports.to_string()).unwrap();
        let name = Name::from_static(PROVIDER);
        let provider = Inventory {
            live: RefCell::new(vec!["late".to_owned().into()]),
            list_down: Cell::new(true),
            blocked: Cell::new(None),
        };
        let reap = || Record::open(dir).unwrap().reap(&[(&name, &provider)]);
        let remove = || Record::remove(dir, || Ok(true), |_| ()).unwrap();
        let outcome = || {
            serde_json::from_slice::<Value>(&fs::read(dir.join("outcome.json")).unwrap()).unwrap()
        };
        let pending = || {
            assert!(!record.settled_copy().unwrap());
            assert_eq!(remove(), None);
            let saved = outcome();
            assert_eq!(saved["state"], "failed");
            assert_eq!(saved["cleanup"], "pending");
        };
        let result = if reached { reap() } else { record.reap(&[]) }.unwrap();
        assert!(result.lost && result.sockets.is_none() && dir.join("sockets").is_dir());
        if reached {
            assert!(result.failed.unwrap().contains("list unavailable"));
        } else {
            assert_eq!(result.failed, None);
        }
        pending();

        provider.list_down.set(false);
        let temporary = dir.join(".outcome.json.partial");
        fs::create_dir(&temporary).unwrap();
        assert!(reap().unwrap_err().contains(".outcome.json.partial"));
        assert!(provider.live.borrow().is_empty());
        assert!(dir.join("reaps.jsonl").is_file());
        fs::remove_dir(temporary).unwrap();
        pending();
        assert!(!record.reap(&[]).unwrap().lost);
        pending();

        let done = reap().unwrap();
        assert!(!done.lost && done.failed.is_none());
        assert_eq!(
            outcome(),
            json!({"state": "failed", "reason": "its driver ended without an outcome"})
        );
        assert!(record.settled_copy().unwrap());
        assert_eq!(remove(), Some(()));
    }
}

#[test]
fn a_failed_discovery_keeps_the_record_until_a_full_sweep() {
    for original in [
        None,
        Some(json!({"state":"finished", "verdict":{"new":"opaque"}, "cleanup_error":"earlier"})),
        Some(json!({"state": "failed", "reason": "stopped"})),
        Some(json!({"state": "interrupted", "signal": "SIGTERM"})),
    ] {
        let runs = TestDir::new();
        let record = lost_run(&runs, &[]);
        let dir = record.dir();
        let reports = json!({"providers": {PROVIDER: {"report": null}}});
        fs::write(dir.join("provider.json"), reports.to_string()).unwrap();
        let path = dir.join("outcome.json");
        if let Some(report) = &original {
            fs::write(&path, report.to_string()).unwrap();
        }
        let redo = dir.join(ownership::REDO);
        fs::remove_file(&redo).unwrap();
        std::os::unix::fs::symlink("/dev/full", &redo).unwrap();
        let mut provider = Noting {
            listing: vec!["late-listed".to_owned().into(), "other".to_owned().into()],
            ..Noting::default()
        };
        let name = Name::from_static(PROVIDER);
        let first = record.reap(&[(&name, &provider)]).unwrap();
        assert_eq!(first.lost, original.is_none());
        let failure = first.failed.unwrap();
        assert!(
            failure.contains("late-listed") && failure.contains("writing sandbox ownership"),
            "{failure}"
        );
        assert_eq!(provider.deletes.take(), Vec::<String>::new());
        assert!(!record.settled_copy().unwrap());
        assert_eq!(Record::remove(dir, || Ok(true), |_| ()).unwrap(), None);
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["cleanup"], "pending");
        assert_eq!(
            saved["unrecorded_sandboxes"],
            json!({PROVIDER: ["late-listed", "other"]})
        );

        fs::remove_file(&redo).unwrap();
        fs::File::create_new(redo).unwrap();
        provider.listing.clear();
        let temporary = dir.join(".outcome.json.partial");
        fs::create_dir(&temporary).unwrap();
        let error = record.reap(&[(&name, &provider)]).unwrap_err();
        assert!(error.contains(".outcome.json.partial"), "{error}");
        assert_eq!(provider.deletes.take(), Vec::<String>::new());
        let journal = fs::read(dir.join(ownership::FILE)).unwrap();
        fs::remove_dir(&temporary).unwrap();
        let reopened = Record::open(dir).unwrap();
        assert!(!reopened.reap(&[]).unwrap().lost);
        assert!(!reopened.settled_copy().unwrap());
        let retry = reopened.reap(&[(&name, &provider)]).unwrap();
        assert_eq!(retry.failed, None);
        assert_eq!(provider.deletes.take(), ["late-listed, other"]);
        assert_eq!(fs::read(dir.join(ownership::FILE)).unwrap(), journal);
        assert!(record.settled_copy().unwrap());
        if let Some(original) = original {
            let restored: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(restored, original);
        }
        fs::create_dir(temporary).unwrap();
        assert_eq!(record.reap(&[(&name, &provider)]).unwrap().failed, None);
        assert_eq!(provider.deletes.take(), Vec::<String>::new());
        provider.listing.push("late-listed".to_owned().into());
        assert_eq!(record.reap(&[(&name, &provider)]).unwrap().failed, None);
        assert_eq!(provider.deletes.take(), ["late-listed"]);
    }
}

#[test]
fn damaged_discoveries_cannot_authorize_deletion_or_pruning() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &[]);
    let dir = record.dir();
    let name = Name::from_static(PROVIDER);
    let mut provider = Noting {
        listing: vec!["late-listed".to_owned().into()],
        ..Noting::default()
    };
    let redo = dir.join(ownership::REDO);
    fs::remove_file(&redo).unwrap();
    std::os::unix::fs::symlink("/dev/full", &redo).unwrap();
    let failed = record.reap(&[(&name, &provider)]).unwrap().failed.unwrap();
    assert!(failed.contains("late-listed"), "{failed}");
    fs::remove_file(&redo).unwrap();
    fs::File::create_new(redo).unwrap();
    provider.listing.clear();

    let path = dir.join("outcome.json");
    let saved = fs::read_to_string(&path).unwrap();
    let journal = fs::read(dir.join(ownership::FILE)).unwrap();
    for damaged in [
        saved.replace("late-listed", "late-listee"),
        saved.replace(r#""late-listed""#, "null"),
        saved.replace(PROVIDER, "another"),
        saved.replace("unrecorded_sandboxes", "unknown"),
        saved.replace("unrecorded_checksum", "unknown"),
        saved.replace("sha256:", "unknown:"),
    ] {
        assert_ne!(damaged, saved);
        fs::write(&path, &damaged).unwrap();
        let why = record.reap(&[(&name, &provider)]).unwrap_err();
        assert!(why.contains("unrecorded"), "{why}");
        assert_eq!(provider.deletes.take(), Vec::<String>::new());
        assert_eq!(fs::read(dir.join(ownership::FILE)).unwrap(), journal);
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
        assert!(!record.settled_copy().unwrap());
        assert_eq!(Record::remove(dir, || Ok(true), |_| ()).unwrap(), None);
    }

    let damaged = saved.replace("cleanup", "unknown");
    assert_ne!(damaged, saved);
    fs::write(&path, &damaged).unwrap();
    let why = record.reap(&[(&name, &provider)]).unwrap_err();
    assert!(why.contains("without pending cleanup"), "{why}");
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert_eq!(fs::read(dir.join(ownership::FILE)).unwrap(), journal);
    assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
    assert!(record.settled_copy().is_err());
    assert!(Record::remove(dir, || Ok(true), |_| ()).is_err());

    let other = runs.path().join("20261108-121200-0a00000e");
    begin_record(&other).unwrap();
    fs::write(other.join("driver.pid"), "4242\n").unwrap();
    fs::write(other.join("outcome.json"), &saved).unwrap();
    let copied = Record::open(&other).unwrap();
    let why = copied.reap(&[(&name, &provider)]).unwrap_err();
    assert!(why.contains("checksum"), "{why}");
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert_eq!(Record::remove(&other, || Ok(true), |_| ()).unwrap(), None);
}

#[test]
fn a_failed_outcome_write_still_records_deletions() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a"]);
    let dir = record.dir();
    let blocked = dir.join(".outcome.json.partial");
    fs::create_dir(&blocked).unwrap();
    let name = Name::from_static(PROVIDER);
    let provider = Noting::default();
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
    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        assert_eq!(run.as_str(), ENDED);
        if self.list_down.get() {
            return Err("list unavailable".into());
        }
        Ok(self.live.borrow().clone())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        assert_eq!(run.as_str(), ENDED);
        let mut failures = Vec::new();
        for id in ids {
            if self.blocked.get() == Some(id.as_str()) {
                failures.push((id.clone(), "delete unavailable".into()));
            } else {
                self.live.borrow_mut().retain(|held| held != id);
            }
        }
        Undeleted::of(failures)
    }
}

#[test]
fn a_damaged_removal_cannot_clear_another_sandbox() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["box1"]);
    let dir = record.dir();
    fs::write(dir.join("outcome.json"), r#"{"state":"finished"}"#).unwrap();
    let name = Name::from_static(PROVIDER);
    let provider = Inventory {
        live: RefCell::new(vec![SandboxId::from("box0".to_owned())]),
        list_down: Cell::new(false),
        blocked: Cell::new(Some("box1")),
    };
    let reap = || record.reap(&[(&name, &provider)]);
    let partial = reap().unwrap();
    assert!(partial.failed.unwrap().contains("delete unavailable"));
    assert_eq!(
        partial.sandboxes,
        [(name.clone(), vec![SandboxId::from("box0".to_owned())])]
    );
    assert!(!record.settled_copy().unwrap());
    let path = dir.join("reaps.jsonl");
    let line = fs::read_to_string(&path).unwrap();
    let receipt: Value = serde_json::from_str(&line).unwrap();
    let slots = &receipt["slots"];
    assert_eq!(slots.as_array().unwrap().len(), 1);
    let slots = format!(r#""slots":{slots}"#);
    for damaged in [
        line.replace("box0", "box1"),
        line.replace(PROVIDER, "other"),
        line.replace(r#""at_ns":""#, r#""at_ns":"0"#),
        line.replace("removed", "unknown"),
        line.replace(&slots, r#""slots":["jobs/0"]"#),
        line.replace(&slots, r#""slots":null"#),
        line.replace('}', r#","extra":0}"#),
        line.trim_end().to_owned(),
    ] {
        assert_ne!(damaged, line);
        fs::write(&path, &damaged).unwrap();
        assert!(record.settled_copy().unwrap_err().contains("reaps.jsonl"));
        assert!(reap().unwrap_err().contains("reaps.jsonl"));
        assert!(Record::remove(dir, || Ok(true), |_| ()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
    }

    let other = runs.path().join("20261108-121200-0a00000e");
    begin_record(&other).unwrap();
    fs::write(other.join("outcome.json"), r#"{"state":"finished"}"#).unwrap();
    fs::write(other.join("reaps.jsonl"), line).unwrap();
    assert!(Record::open(&other).unwrap().settled_copy().is_err());
}

#[test]
fn a_removal_only_clears_the_created_sandbox_on_its_provider() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["box"]);
    let dir = record.dir();
    fs::write(dir.join("outcome.json"), r#"{"state":"finished"}"#).unwrap();
    let name = Name::from_static(PROVIDER);
    let provider = Noting::default();
    let reap = || record.reap(&[(&name, &provider)]);
    assert!(reap().unwrap().failed.is_none());
    assert!(record.settled_copy().unwrap());

    let file = fs::File::create(dir.join(ownership::FILE)).unwrap();
    ownership::initialize(&file).unwrap();
    let mut writer = ownership::Writer::new(ENDED);
    for receipt in [
        Receipt::Created {
            provider: Name::from_static("other"),
            id: "box".into(),
            delete: None,
        },
        Receipt::Launch {
            provider: name.clone(),
            launch: Name::from_static("box"),
        },
        Receipt::Pending {
            provider: name.clone(),
            id: "box".into(),
            operation: Value::Null,
        },
    ] {
        writer
            .append("jobs/0", Some(receipt), |at, bytes| {
                file.write_all_at(bytes, at)
            })
            .unwrap();
        assert!(!record.settled_copy().unwrap());
    }
    assert!(reap().unwrap().failed.unwrap().contains("still pending"));
    assert_eq!(provider.deletes.take(), ["box"]);
}

#[test]
fn a_published_answer_survives_driver_loss_and_cleanup_retries() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &[]);
    let dir = record.dir();
    let pid = fs::File::open(dir.join("driver.pid")).unwrap();
    pid.lock().unwrap();
    let reports = json!({"providers": {PROVIDER: {"report": null}}});
    fs::write(dir.join("provider.json"), reports.to_string()).unwrap();
    let answer = json!({
        "state":"finished", "cleanup":"pending", "agents":[],
        "verdict":{"kind":"returned", "result":{"values":[{"name":"score","value":42}]}},
    });
    let path = dir.join("outcome.json");
    fs::write(&path, answer.to_string()).unwrap();
    let report = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(record.ending().unwrap(), None);
    let expected = Ending::Returned {
        values: vec![(Name::from_static("score"), json!(42))],
    };
    assert_eq!(record.wait(|| drop(pid)).unwrap(), expected);
    assert_eq!(record.ending().unwrap().as_ref(), Some(&expected));
    assert!(!record.settled_copy().unwrap());
    assert!(Record::remove(dir, || Ok(true), |_| ()).unwrap().is_none());

    let name = Name::from_static(PROVIDER);
    let provider = Inventory {
        live: RefCell::new(vec![SandboxId::from("judge".to_owned())]),
        list_down: Cell::new(false),
        blocked: Cell::new(Some("judge")),
    };
    let reap = || record.reap(&[(&name, &provider)]);
    assert!(!record.reap(&[]).unwrap().lost);
    let blocked = reap().unwrap();
    assert!(!blocked.lost && blocked.failed.unwrap().contains("delete unavailable"));
    assert_eq!(blocked.sandboxes, Vec::new());
    assert_eq!(report(), answer);
    assert!(!record.settled_copy().unwrap());
    provider.blocked.set(None);
    let temporary = dir.join(".outcome.json.partial");
    fs::create_dir(&temporary).unwrap();
    assert!(reap().unwrap_err().contains(".outcome.json.partial"));
    assert!(provider.live.borrow().is_empty());
    assert_eq!(report(), answer);
    assert!(!record.settled_copy().unwrap());
    fs::remove_dir(&temporary).unwrap();
    let done = reap().unwrap();
    assert!(!done.lost && done.failed.is_none());
    let mut completed = answer;
    completed.as_object_mut().unwrap().remove("cleanup");
    assert_eq!(report(), completed);
    assert!(record.settled_copy().unwrap());
    assert_eq!(
        record.wait(|| panic!("the driver is gone")).unwrap(),
        expected
    );
    assert!(!reap().unwrap().lost);
    assert_eq!(report(), completed);
}

#[test]
fn a_return_in_the_log_and_a_partial_publication_are_not_a_verdict() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &[]);
    let returned = json!([{"name": "score", "value": 42}]);
    let event = json!({"kind":"call_returned", "job":0, "returned":returned});
    let line = json!({"seq":0,"at_ns":"1","event":event,"actions":[{"kind":"finish"}]});
    fs::write(record.dir().join("log.jsonl"), format!("{line}\n")).unwrap();
    let partial = json!({
        "state":"finished","agents":[],"cleanup":"pending",
        "verdict":{"kind":"returned","result":{"values":returned}},
    });
    fs::write(record.dir().join(".verdict.partial"), partial.to_string()).unwrap();
    assert_eq!(record.ending().unwrap(), Some(Ending::Lost));
    let reaped = record.reap(&[]).unwrap();
    assert!(reaped.lost && reaped.failed.is_none());
    assert!(matches!(
        record.ending().unwrap(),
        Some(Ending::Stopped(Stopped::Failed(_)))
    ));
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
        live: RefCell::new(vec![a.clone(), b.clone(), late.clone()]),
        list_down: Cell::new(true),
        blocked: Cell::new(Some("b")),
    };
    let reap = || record.reap(&[(&name, &provider)]);
    let first = reap().unwrap();
    assert_eq!(*provider.live.borrow(), [b.clone(), late.clone()]);
    let failed = first.failed.unwrap();
    assert!(
        failed.contains("list unavailable") && failed.contains("delete unavailable"),
        "{failed}"
    );
    assert_eq!(first.sandboxes, Vec::new());
    assert!(first.sockets.is_none() && dir.join("sockets").is_dir());
    assert!(record.reap(&[]).unwrap().sockets.is_none());
    assert!(dir.join("sockets").is_dir());
    provider.blocked.set(None);
    let second = reap().unwrap();
    assert_eq!(*provider.live.borrow(), std::slice::from_ref(&late));
    assert!(second.failed.unwrap().contains("list unavailable"));
    assert_eq!(second.sandboxes, Vec::new());
    assert!(second.sockets.is_none() && dir.join("sockets").is_dir());
    assert!(!dir.join("reaps.jsonl").exists());
    assert!(!record.settled_copy().unwrap());
    assert!(Record::remove(dir, || Ok(true), |_| ()).unwrap().is_none());
    assert!(record.reap(&[]).unwrap().sockets.is_none());
    assert!(dir.join("sockets").is_dir());
    provider.list_down.set(false);
    let last = reap().unwrap();
    assert!(last.failed.is_none());
    assert!(record.settled_copy().unwrap());
    assert_eq!(last.sandboxes, [(name.clone(), vec![late, a, b])]);
    assert!(provider.live.borrow().is_empty());
    assert_eq!(last.sockets, Some(dir.join("sockets")));
    let receipts = fs::read_to_string(dir.join("reaps.jsonl")).unwrap();
    let ids: Vec<Value> = receipts
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids, ["late", "a", "b"]);
}

#[test]
fn pruning_requires_current_readable_records_and_confirmed_release() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["owned"]);
    let dir = record.dir();
    let header = dir.join("record.json");
    let file = dir.join(ownership::FILE);
    let remove = || Record::remove(dir, || Ok(true), |_| ());
    assert_eq!(remove().unwrap(), None);
    let provider = Noting::default();
    let on = Name::from_static(PROVIDER);
    assert!(record.reap(&[(&on, &provider)]).unwrap().failed.is_none());
    let current = fs::read(&header).unwrap();
    fs::write(
        &header,
        r#"{"record_version":"pumpkin.record/v1","args":[]}"#,
    )
    .unwrap();
    assert_eq!(remove().unwrap(), None);
    assert!(Record::open(dir).is_err());
    fs::write(header, current).unwrap();
    let bytes = fs::read(&file).unwrap();
    fs::write(&file, &bytes[..bytes.len() - 1]).unwrap();
    assert!(remove().is_err());
    assert!(dir.is_dir());
    fs::write(file, bytes).unwrap();
    assert_eq!(remove().unwrap(), Some(()));
    assert!(!dir.exists());
}

struct Located {
    id: &'static str,
    list_failed: bool,
}

impl Sweep for Located {
    fn list(&self, _: &RunTag) -> Result<Vec<SandboxId>, String> {
        if self.list_failed {
            return Err("inventory unavailable".into());
        }
        Ok(Vec::new())
    }

    fn locate(&self, _: &RunTag, launch: &Name) -> Result<SandboxId, String> {
        assert_eq!(launch.as_str(), "job-1");
        Ok(self.id.to_owned().into())
    }

    fn confirm(&self, _: &RunTag, id: &SandboxId, operation: &Value) -> Result<(), String> {
        assert_eq!(operation, &json!(42));
        assert_eq!(id.as_str(), self.id);
        Ok(())
    }

    fn delete(&self, _: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        assert_eq!(ids, [SandboxId::from(self.id.to_owned())]);
        Undeleted::of(vec![(ids[0].clone(), "still running".into())])
    }
}

#[test]
fn a_later_allocation_needs_its_own_removal() {
    let name = Name::from_static(PROVIDER);
    let launch = || Receipt::Launch {
        provider: name.clone(),
        launch: Name::from_static("job-1"),
    };
    let operation = || Receipt::Pending {
        provider: name.clone(),
        id: "a".into(),
        operation: json!(42),
    };
    for (delayed, id, finished, list_failed) in [
        (launch(), "b", false, false),
        (launch(), "a", false, false),
        (operation(), "a", true, false),
        (launch(), "a", true, true),
        (operation(), "a", false, true),
    ] {
        check_recovery(delayed, &Located { id, list_failed }, finished);
    }
}

#[expect(clippy::unwrap_used, reason = "a failed recovery fails the test")]
fn check_recovery(delayed: Receipt, located: &Located, finished: bool) {
    let name = Name::from_static(PROVIDER);
    let id = located.id;
    let runs = TestDir::new();
    let record = with_claims(&runs, [created("a"), delayed]);
    let dir = record.dir();
    let path = dir.join(ownership::FILE);
    let outcome = dir.join("outcome.json");
    if finished {
        fs::write(&outcome, r#"{"state":"finished"}"#).unwrap();
    }
    let reap = |sweep: &dyn Sweep| Record::open(dir).unwrap().reap(&[(&name, sweep)]).unwrap();
    let provider = Noting::default();
    let first = reap(&provider);
    assert_eq!(first.lost, !finished);
    assert!(first.failed.unwrap().contains("still pending"));
    assert_eq!(provider.deletes.take(), ["a"]);
    assert!(!record.settled_copy().unwrap());
    let receipts = dir.join("reaps.jsonl");
    let earlier = fs::read(&receipts).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&earlier).unwrap()["slots"],
        json!(["jobs/0"])
    );
    let copy = fs::read(&path).unwrap();

    let error = reap(located).failed.unwrap();
    assert!(error.contains("still running"));
    assert_eq!(error.contains("inventory unavailable"), located.list_failed);
    assert_eq!(fs::read(&receipts).unwrap(), earlier);
    let snapshot = Snapshot::read(ENDED, fs::File::open(&path).unwrap()).unwrap();
    assert!(
        matches!(&snapshot.slots["jobs/1"], Receipt::Created { id: assigned, .. } if assigned == id)
    );
    assert!(!record.settled_copy().unwrap());
    assert_eq!(Record::remove(dir, || Ok(true), |_| ()).unwrap(), None);

    if located.list_failed {
        let blocked = dir.join(".reaps.jsonl.partial");
        fs::create_dir(&blocked).unwrap();
        let error = reap(&provider).failed.unwrap();
        assert!(error.contains(".reaps.jsonl.partial"));
        assert_eq!(provider.deletes.take(), [id]);
        assert_eq!(fs::read(&receipts).unwrap(), earlier);
        assert!(!record.settled_copy().unwrap());
        fs::remove_dir(blocked).unwrap();
    }

    assert!(reap(&provider).failed.is_none());
    assert_eq!(provider.deletes.take(), [id]);
    assert!(record.settled_copy().unwrap());
    let later = fs::read(&receipts).unwrap();
    let new = later.strip_prefix(earlier.as_slice()).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(new).unwrap()["slots"],
        json!(["jobs/1"])
    );
    // A cut during refresh can leave new removals beside the old journal.
    let original = Snapshot::read(ENDED, copy.as_slice()).unwrap();
    let report = fs::read(outcome).unwrap();
    let state = if finished { "finished" } else { "failed" };
    assert_eq!(
        serde_json::from_slice::<Value>(&report).unwrap()["state"],
        state
    );
    assert!(!runtime::settled(ENDED, Some(&report), || Ok(original), &later).unwrap());
    assert!(reap(&provider).failed.is_none());
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert_eq!(Record::remove(dir, || Ok(true), |_| ()).unwrap(), Some(()));
}

const LEGACY: &str = concat!(
    r#"{"reaped":"removed","provider":"simulated","id":"a","at_ns":"1","#,
    r#""checksum":"sha256:e9dad333a4b94155aa1de7014d000650783d5e8fcc5b67885ca8c8135764a7b6"}"#,
    "\n"
);

#[test]
fn unscoped_removals_require_fresh_confirmation() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["a", "a"]);
    let dir = record.dir();
    fs::write(dir.join("outcome.json"), r#"{"state":"finished"}"#).unwrap();
    let path = dir.join("reaps.jsonl");
    fs::write(&path, LEGACY).unwrap();
    assert!(!record.settled_copy().unwrap());
    assert_eq!(Record::remove(dir, || Ok(true), |_| ()).unwrap(), None);
    let provider = Noting::default();
    let name = Name::from_static(PROVIDER);
    assert!(record.reap(&[(&name, &provider)]).unwrap().failed.is_none());
    assert_eq!(provider.deletes.take(), ["a"]);
    let receipts = fs::read_to_string(&path).unwrap();
    let new: Value = serde_json::from_str(receipts.strip_prefix(LEGACY).unwrap()).unwrap();
    assert_eq!(new["slots"], json!(["jobs/0", "jobs/1"]));
    assert!(record.settled_copy().unwrap());
    fs::write(&path, receipts.replace("jobs/0", "jobs/1")).unwrap();
    assert!(record.settled_copy().unwrap_err().contains("reaps.jsonl"));
}

#[test]
fn an_unresolved_launch_filters_the_listing_in_provider_order() {
    let runs = TestDir::new();
    let name = Name::from_static(PROVIDER);
    let pending = Receipt::Launch {
        provider: name.clone(),
        launch: Name::from_static("job-3"),
    };
    let record = with_claims(&runs, [created("a"), created("b"), created("c"), pending]);
    let provider = Noting {
        listing: ["c", "unknown", "b", "c"]
            .map(|id| id.to_owned().into())
            .into(),
        ..Noting::default()
    };
    let reaped = record.reap(&[(&name, &provider)]).unwrap();
    assert!(reaped.failed.unwrap().contains("still pending"));
    assert_eq!(provider.deletes.take(), ["c, b, a"]);
    assert!(!record.settled_copy().unwrap());
}

#[test]
fn an_unscoped_removal_cannot_authorize_deleting_a_hidden_launch() {
    let name = Name::from_static(PROVIDER);
    let launch = Receipt::Launch {
        provider: name.clone(),
        launch: Name::from_static("job-1"),
    };
    let runs = TestDir::new();
    let record = with_claims(&runs, [created("a"), launch, created("b")]);
    let dir = record.dir();
    let receipts = dir.join("reaps.jsonl");
    fs::write(&receipts, LEGACY).unwrap();
    let reap = |sweep: &dyn Sweep| Record::open(dir).unwrap().reap(&[(&name, sweep)]).unwrap();
    let mut provider = Noting::default();
    assert!(reap(&provider).failed.unwrap().contains("still pending"));
    assert_eq!(provider.deletes.take(), ["b"]);
    provider.listing.push("a".to_owned().into());
    assert!(reap(&provider).failed.unwrap().contains("still pending"));
    assert_eq!(provider.deletes.take(), Vec::<String>::new());
    assert_eq!(Record::remove(dir, || Ok(true), |_| ()).unwrap(), None);

    let visible = Located {
        id: "a",
        list_failed: false,
    };
    assert!(reap(&visible).failed.unwrap().contains("still running"));
    assert!(!record.settled_copy().unwrap());
    provider.listing.clear();
    assert!(reap(&provider).failed.is_none());
    assert_eq!(provider.deletes.take(), ["a"]);
    assert!(record.settled_copy().unwrap());
    let history = fs::read_to_string(receipts).unwrap();
    let mut lines = history.strip_prefix(LEGACY).unwrap().lines();
    let mut slots =
        || serde_json::from_str::<Value>(lines.next().unwrap()).unwrap()["slots"].clone();
    assert_eq!(slots(), json!(["jobs/2"]));
    assert_eq!(slots(), json!(["jobs/0", "jobs/1"]));
    assert_eq!(lines.next(), None);
}

#[test]
fn a_reused_id_can_belong_to_another_launch_in_the_same_inventory() {
    let first = Name::from_static(PROVIDER);
    let alias = Name::from_static("alias");
    for second in [&first, &alias] {
        let runs = TestDir::new();
        let launch = |on: &Name, job| Receipt::Launch {
            provider: on.clone(),
            launch: Name::from_static(job),
        };
        let record = with_claims(&runs, [launch(&first, "job-0"), launch(second, "job-1")]);
        let dir = record.dir();
        let path = dir.join("reaps.jsonl");
        let reap = |account: &Noting| {
            Record::open(dir)
                .unwrap()
                .reap(&[(&first, account), (&alias, account)])
                .unwrap()
        };
        let mut account = Noting {
            visible: Some(Name::from_static("job-0")),
            ..Noting::default()
        };
        assert!(
            reap(&account)
                .failed
                .unwrap()
                .contains("launch not visible")
        );
        assert_eq!(account.deletes.take(), ["a"]);
        let before = fs::read(&path).unwrap();
        if second == &alias {
            // The older build recorded the first deletion without its slot.
            fs::write(&path, LEGACY).unwrap();
        }
        account.visible = None;
        account.listing.push("a".to_owned().into());
        assert!(
            reap(&account)
                .failed
                .unwrap()
                .contains("launch not visible")
        );
        assert_eq!(account.deletes.take(), Vec::<String>::new());
        assert!(!record.settled_copy().unwrap());

        account.listing.clear();
        account.visible = Some(Name::from_static("job-1"));
        assert!(reap(&account).failed.is_none());
        let deletes = account.deletes.take();
        if second == &alias {
            assert_eq!(deletes, ["a", "a"]);
        } else {
            assert_eq!(deletes, ["a"]);
            assert!(fs::read(&path).unwrap().starts_with(&before));
        }
        assert!(record.settled_copy().unwrap());
        assert!(reap(&account).failed.is_none());
        assert_eq!(account.deletes.take(), Vec::<String>::new());
    }
}

#[test]
fn a_claim_in_another_region_cannot_clear_a_listed_sandbox() {
    let east = Name::from_static("east");
    let west = Name::from_static("west");
    let inventory = |ids: &[&str]| Inventory {
        live: RefCell::new(
            ids.iter()
                .map(|id| SandboxId::from((*id).to_owned()))
                .collect(),
        ),
        list_down: Cell::new(false),
        blocked: Cell::new(None),
    };
    for listed in [true, false] {
        let runs = TestDir::new();
        let record = with_claims(
            &runs,
            [Receipt::Created {
                provider: east.clone(),
                id: "box".into(),
                delete: None,
            }],
        );
        let left = inventory(if listed { &["box"] } else { &[] });
        let right = inventory(&["box", "other"]);
        let reap = || record.reap(&[(&east, &left), (&west, &right)]).unwrap();
        let released = reap();
        assert_eq!(released.failed, None);
        assert!(left.live.borrow().is_empty() && right.live.borrow().is_empty());
        let expected = [(&east, &["box"][..]), (&west, &["box", "other"][..])];
        assert_eq!(released.sandboxes.len(), expected.len());
        for ((name, ids), (provider, held)) in released.sandboxes.iter().zip(expected) {
            assert_eq!(name, provider);
            assert!(ids.iter().map(SandboxId::as_str).eq(held.iter().copied()));
        }
        assert!(record.settled_copy().unwrap());
    }
}

#[test]
fn a_relisted_allocation_needs_a_fresh_slot_after_a_manual_reap() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &[]);
    let dir = record.dir();
    fs::write(dir.join("outcome.json"), r#"{"state":"finished"}"#).unwrap();
    let provider = Name::from_static(PROVIDER);
    let id = SandboxId::from("box".to_owned());
    let service = Inventory {
        live: RefCell::new(vec![id.clone()]),
        list_down: Cell::new(false),
        blocked: Cell::new(None),
    };
    let reap = || record.reap(&[(&provider, &service)]).unwrap();
    assert!(reap().failed.is_none());
    assert!(record.settled_copy().unwrap());

    service.live.borrow_mut().extend([id.clone(), id.clone()]);
    service.blocked.set(Some("box"));
    let error = reap().failed.unwrap();
    assert!(
        error.contains("delete unavailable") && error.contains("box") && error.contains(PROVIDER),
        "{error}"
    );
    assert!(!record.settled_copy().unwrap());
    assert!(Record::remove(dir, || Ok(true), |_| ()).unwrap().is_none());

    service.live.borrow_mut().clear();
    service.blocked.set(None);
    let later = reap();
    assert_eq!(later.failed, None);
    assert_eq!(later.sandboxes, [(provider.clone(), vec![id])]);
    assert!(record.settled_copy().unwrap());
    let removals = fs::read_to_string(dir.join("reaps.jsonl")).unwrap();
    let mut rows = removals
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    let first = rows.next().unwrap();
    let second = rows.next().unwrap();
    assert_ne!(first["slots"], second["slots"]);
    assert!(rows.next().is_none());
}

#[test]
fn two_listings_without_a_claim_leave_both_names_for_the_operator() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &[]);
    let first = Name::from_static("east");
    let second = Name::from_static("west");
    let id = SandboxId::from("box".to_owned());
    let mut east = Noting {
        listing: vec![id.clone()],
        ..Noting::default()
    };
    let mut west = Noting {
        listing: vec![id.clone()],
        ..Noting::default()
    };
    let result = record.reap(&[(&first, &east), (&second, &west)]).unwrap();
    let error = result.failed.unwrap();
    assert!(
        error.contains("east") && error.contains("west") && error.contains("box"),
        "{error}"
    );
    assert_eq!(east.deletes.take(), Vec::<String>::new());
    assert_eq!(west.deletes.take(), Vec::<String>::new());
    assert!(!record.settled_copy().unwrap());
    east.listing.clear();
    west.listing.clear();
    let result = record.reap(&[(&first, &east), (&second, &west)]).unwrap();
    assert_eq!(result.failed, None);
    assert_eq!(east.deletes.take(), ["box"]);
    assert_eq!(west.deletes.take(), ["box"]);
    assert!(record.settled_copy().unwrap());
}
