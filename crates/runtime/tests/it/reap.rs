//! Reaping runs from their records and what the provider still holds.

use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::FileExt as _;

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
    deletes: RefCell<Vec<String>>,
}

impl Sweep for Noting {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        assert_eq!(run.as_str(), ENDED);
        let named: Vec<_> = ids.iter().map(SandboxId::as_str).collect();
        self.deletes.borrow_mut().push(named.join(", "));
        Ok(())
    }

    fn list(&self, run: &RunTag) -> Result<Vec<SandboxId>, String> {
        assert_eq!(run.as_str(), ENDED);
        Ok(Vec::new())
    }
}

#[expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
fn lost_run(runs: &TestDir, ids: &[&str]) -> Record {
    let dir = runs.path().join(ENDED);
    begin_record(&dir).unwrap();
    fs::write(dir.join("driver.pid"), "4242\n").unwrap();
    fs::create_dir(dir.join("sockets")).unwrap();
    let file = fs::File::options()
        .write(true)
        .open(dir.join(ownership::FILE))
        .unwrap();
    let mut log = ownership::Writer::new(ENDED);
    for (index, id) in ids.iter().enumerate() {
        let receipt = ownership::Receipt::Created {
            provider: Name::from_static(PROVIDER),
            id: (*id).to_owned(),
            delete: None,
        };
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
    assert!(reap().unwrap().failed.is_some());
    assert!(!record.ended_clean().unwrap());
    let path = dir.join("reaps.jsonl");
    let line = fs::read_to_string(&path).unwrap();
    let since = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    for damaged in [
        line.replace("box0", "box1"),
        line.replace(PROVIDER, "other"),
        line.replace(r#""at_ns":""#, r#""at_ns":"0"#),
        line.replace("removed", "unknown"),
        line.replace('}', r#","extra":0}"#),
        line.trim_end().to_owned(),
    ] {
        fs::write(&path, &damaged).unwrap();
        assert!(record.ended_clean().unwrap_err().contains("reaps.jsonl"));
        assert!(reap().unwrap_err().contains("reaps.jsonl"));
        assert!(Record::remove(dir, since, |_| ()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
    }

    let other = runs.path().join("20261108-121200-0a00000e");
    begin_record(&other).unwrap();
    fs::write(other.join("outcome.json"), r#"{"state":"finished"}"#).unwrap();
    fs::write(other.join("reaps.jsonl"), line).unwrap();
    assert!(Record::open(&other).unwrap().ended_clean().is_err());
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
    assert!(record.ended_clean().unwrap());

    let file = fs::File::create(dir.join(ownership::FILE)).unwrap();
    ownership::initialize(&file).unwrap();
    let mut writer = ownership::Writer::new(ENDED);
    for receipt in [
        ownership::Receipt::Created {
            provider: Name::from_static("other"),
            id: "box".into(),
            delete: None,
        },
        ownership::Receipt::Launch {
            provider: name.clone(),
            launch: Name::from_static("box"),
        },
        ownership::Receipt::Pending {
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
        assert!(!record.ended_clean().unwrap());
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
    let copied = fs::metadata(&path).unwrap().modified().unwrap();
    let report = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(record.ending().unwrap(), None);
    let expected = Ending::Returned {
        values: vec![(Name::from_static("score"), json!(42))],
    };
    assert_eq!(record.wait(|| drop(pid)).unwrap(), expected);
    assert_eq!(record.ending().unwrap().as_ref(), Some(&expected));
    assert!(!record.ended_clean().unwrap());
    assert!(Record::remove(dir, copied, |_| ()).unwrap().is_none());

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
    assert_eq!(report(), answer);
    assert!(!record.ended_clean().unwrap());
    provider.blocked.set(None);
    let temporary = dir.join(".outcome.json.partial");
    fs::create_dir(&temporary).unwrap();
    assert!(reap().unwrap_err().contains(".outcome.json.partial"));
    assert!(provider.live.borrow().is_empty());
    assert_eq!(report(), answer);
    assert!(!record.ended_clean().unwrap());
    fs::remove_dir(&temporary).unwrap();
    let done = reap().unwrap();
    assert!(!done.lost && done.failed.is_none());
    let mut completed = answer;
    completed.as_object_mut().unwrap().remove("cleanup");
    assert_eq!(report(), completed);
    assert!(record.ended_clean().unwrap());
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
    let copied = fs::metadata(&outcome).unwrap().modified().unwrap();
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
    assert!(!record.ended_clean().unwrap());
    assert!(Record::remove(dir, copied, |_| ()).unwrap().is_none());
    assert!(record.reap(&[]).unwrap().sockets.is_none());
    assert!(dir.join("sockets").is_dir());
    provider.list_down.set(false);
    let last = reap().unwrap();
    assert!(last.failed.is_none());
    assert_eq!(
        last.ended
            .iter()
            .map(|(_, id)| id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(record.ended_clean().unwrap());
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

#[test]
fn pruning_requires_current_readable_records_and_confirmed_release() {
    let runs = TestDir::new();
    let record = lost_run(&runs, &["owned"]);
    let dir = record.dir();
    let header = dir.join("record.json");
    let file = dir.join(ownership::FILE);
    let remove = || {
        Record::remove(
            dir,
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            |_| (),
        )
    };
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
