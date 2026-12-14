use std::io::{self, Cursor, Seek as _, SeekFrom, Write};

use ownership::{Follow, Receipt, Snapshot, Writer, initialize};
use schema::ir::Name;

const RUN: &str = "example";

fn launch() -> Receipt {
    Receipt::Launch {
        provider: Name::from_static("remote"),
        launch: Name::from_static("agent-0"),
    }
}

fn append(log: &mut Writer, file: &mut Vec<u8>, receipt: Option<Receipt>) -> io::Result<()> {
    log.append("agents/one", receipt, |at, frame| {
        let mut writer = Cursor::new(file);
        writer.seek(SeekFrom::Start(at))?;
        writer.write_all(frame)
    })
}

#[test]
fn live_readers_follow_restarts_and_oversized_pages() -> io::Result<()> {
    let mut file = Vec::new();
    initialize(&mut file)?;
    let initial = file.len();
    let mut log = Writer::new(RUN);
    let mut live = Follow::default();
    for i in 0..60 {
        let change = (i % 2 == 0).then(launch);
        append(&mut log, &mut file, change)?;
        live.advance(RUN, Cursor::new(&file))?;
        assert_eq!(live.slots.len(), usize::from(i % 2 == 0));
    }
    assert!(file.len() > initial);
    let snapshot = Snapshot::read(RUN, file.as_slice())?;
    assert!(snapshot.slots.is_empty());
    let mut resumed = snapshot.writer(RUN);
    let pending = Receipt::Pending {
        provider: Name::from_static("local"),
        id: "job".to_owned(),
        operation: serde_json::json!("x".repeat(16000)),
    };
    append(&mut resumed, &mut file, Some(pending))?;
    live.advance(RUN, Cursor::new(&file))?;
    let snapshot = Snapshot::read(RUN, file.as_slice())?;
    for slots in [live.slots, snapshot.slots] {
        let Receipt::Pending { operation, .. } = &slots["agents/one"] else {
            unreachable!("the last checkpoint set a pending operation")
        };
        assert_eq!(operation.as_str(), Some("x".repeat(16000).as_str()));
    }
    Ok(())
}

#[test]
fn incomplete_or_displaced_records_cannot_discharge_a_launch() -> io::Result<()> {
    let mut empty = Vec::new();
    initialize(&mut empty)?;
    let mut file = empty.clone();
    let mut writer = Writer::new(RUN);
    for _ in 0..40 {
        append(&mut writer, &mut file, Some(launch()))?;
    }
    let size = file.len();
    let rejected = |bytes: &[u8]| assert!(Snapshot::read(RUN, bytes).is_err());
    for cut in [0, 1, empty.len(), size - 1, size - 4096, size - 8192] {
        rejected(&file[..cut]);
    }
    assert!(Snapshot::read("other", &file[..]).is_err());
    for i in [0, 68, 8281, size - 1] {
        file[i] ^= 1;
        rejected(&file);
        file[i] ^= 1;
    }
    let mut erased = file.clone();
    erased[size - 8192..size - 4096].copy_from_slice(&empty[4096..8192]);
    rejected(&erased);
    file.copy_within(..4096, 4096);
    rejected(&file);
    Ok(())
}

#[test]
fn a_failed_append_stops_later_dispatch() -> io::Result<()> {
    let mut writer = Writer::new(RUN);
    let mut file = Vec::new();
    initialize(&mut file)?;
    let result = writer.append("jobs/0", Some(launch()), |_, bytes| {
        file[..400].copy_from_slice(&bytes[..400]);
        Err(io::ErrorKind::StorageFull.into())
    });
    assert_eq!(
        result.err().map(|e| e.kind()),
        Some(io::ErrorKind::StorageFull)
    );
    let mut attempted = false;
    assert!(
        writer
            .append("jobs/1", Some(launch()), |_, _| {
                attempted = true;
                Ok(())
            })
            .is_err()
    );
    assert!(!attempted);
    assert!(Snapshot::read(RUN, &file[..]).is_err());
    Ok(())
}

#[test]
fn recovery_replays_only_the_staged_append_at_the_damaged_boundary() -> io::Result<()> {
    let mut before = Vec::new();
    initialize(&mut before)?;
    let mut log = Writer::new(RUN);
    append(&mut log, &mut before, Some(launch()))?;
    let mut staged = Vec::new();
    log.append("jobs/1", Some(launch()), |at, bytes| {
        staged.extend_from_slice(&at.to_le_bytes());
        staged.extend_from_slice(bytes);
        Ok(())
    })?;
    let at = 4096;
    let frame = &staged[8..];
    for n in [1, 300, 4096] {
        let mut torn = before.clone();
        torn[at..at + n].copy_from_slice(&frame[..n]);
        assert!(Snapshot::read(RUN, &torn[..]).is_err());
        let mut again = torn.clone();
        let interrupted =
            ownership::repair(RUN, Cursor::new(&torn), &staged[..], |offset, bytes| {
                let mut file = Cursor::new(&mut again);
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&bytes[..512])?;
                Err(io::ErrorKind::StorageFull.into())
            });
        assert!(interrupted.is_err());
        assert!(Snapshot::read(RUN, &again[..]).is_err());
        let mut result = again.clone();
        let fixed = ownership::repair(RUN, Cursor::new(&again), &staged[..], |offset, bytes| {
            let mut file = Cursor::new(&mut result);
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(bytes)
        })?;
        assert_eq!(fixed.slots.len(), 2);
        assert_eq!(Snapshot::read(RUN, &result[..])?.slots.len(), 2);
        assert_eq!(result[..at], before[..at]);
        for index in [0, at, at + 22, at * 4] {
            let old = torn[index];
            torn[index] = 0xff;
            assert!(
                ownership::repair(RUN, Cursor::new(&torn), &staged[..], |_, _| panic!()).is_err()
            );
            torn[index] = old;
        }
    }
    Ok(())
}
