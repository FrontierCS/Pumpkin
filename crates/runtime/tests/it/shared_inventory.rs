//! Two configured providers can see the same run in one account.

use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use ownership::{Receipt, Snapshot};
use provider::{RunTag, SandboxId, Sweep, Undeleted};
use runtime::Record;
use schema::ir::Name;
use serde_json::json;
use test_support::TestDir;

use crate::begin_record;

struct Account<'a> {
    journal: &'a Path,
    live: RefCell<Vec<SandboxId>>,
    available: Cell<bool>,
}

impl Sweep for Account<'_> {
    fn list(&self, _: &RunTag) -> Result<Vec<SandboxId>, String> {
        Ok(self.live.borrow().clone())
    }

    fn locate(&self, _: &RunTag, name: &Name) -> Result<SandboxId, String> {
        assert_eq!(name.as_str(), "job-1");
        self.live
            .borrow()
            .iter()
            .find(|id| self.available.get() && id.as_str() == "uncertain")
            .cloned()
            .ok_or_else(|| "launch not visible".to_owned())
    }

    #[expect(clippy::unwrap_used, reason = "an unreadable journal fails the test")]
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        if ids.iter().any(|id| id.as_str() == "uncertain") {
            let file = File::open(self.journal).unwrap();
            let snapshot = Snapshot::read(run.as_str(), file).unwrap();
            assert!(matches!(&snapshot.slots["jobs/1"],
                Receipt::Created { provider, id, .. }
                if provider.as_str() == "second" && id == "uncertain"));
        }
        self.live.borrow_mut().retain(|id| !ids.contains(id));
        Ok(())
    }
}

#[test]
fn a_listing_cannot_erase_another_providers_launch() {
    let runs = TestDir::new();
    let run = "20261108-121200-0a00000d";
    let dir = runs.path().join(run);
    begin_record(&dir).unwrap();
    fs::write(dir.join("driver.pid"), "4242\n").unwrap();
    fs::write(
        dir.join("outcome.json"),
        r#"{"state":"finished","cleanup":"pending"}"#,
    )
    .unwrap();
    let reports = json!({"providers":{"first":{"report":null},"second":{"report":null}}});
    fs::write(dir.join("provider.json"), reports.to_string()).unwrap();

    let first = Name::from_static("first");
    let second = Name::from_static("second");
    let journal = dir.join(ownership::FILE);
    let file = File::options().write(true).open(&journal).unwrap();
    let mut writer = ownership::Writer::new(run);
    let known = Receipt::Created {
        provider: first.clone(),
        id: "known".into(),
        delete: None,
    };
    let launch = Receipt::Launch {
        provider: second.clone(),
        launch: Name::from_static("job-1"),
    };
    for (slot, claim) in [("jobs/0", known), ("jobs/1", launch)] {
        writer
            .append(slot, Some(claim), |at, bytes| file.write_all_at(bytes, at))
            .unwrap();
    }

    let record = Record::open(&dir).unwrap();
    let uncertain = SandboxId::from("uncertain".to_owned());
    let account = Account {
        journal: &journal,
        live: RefCell::new(vec!["known".to_owned().into(), uncertain.clone()]),
        available: Cell::new(false),
    };
    let partial = record.reap(&[(&first, &account)]).unwrap();
    assert!(partial.failed.is_none());
    assert_eq!(*account.live.borrow(), std::slice::from_ref(&uncertain));
    assert!(!record.settled_copy().unwrap());

    let reap = || {
        record
            .reap(&[(&first, &account), (&second, &account)])
            .unwrap()
    };
    assert!(reap().failed.unwrap().contains("launch not visible"));
    assert_eq!(*account.live.borrow(), [uncertain]);
    assert!(!record.settled_copy().unwrap());

    account.available.set(true);
    assert!(reap().failed.is_none());
    assert!(account.live.borrow().is_empty());
    assert!(record.settled_copy().unwrap());
}
