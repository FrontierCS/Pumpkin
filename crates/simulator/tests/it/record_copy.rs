use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use controller_link::record::{Destination, Item, changes, decode_held, transfer};
use controller_link::retry::{self, Attempt};
use controller_link::stream::{Head, Unanswered};
use schema::frame;
use schema::sandbox::tree_mode;

#[path = "../../src/copy/memory.rs"]
mod memory;
use memory::{Memory, stamp};

fn file(wire: &mut Vec<u8>, name: &str, bytes: &[u8]) {
    let item = Item::File {
        path: name.into(),
        stamp: stamp(bytes),
        mode: tree_mode(0o644),
    };
    frame::write(wire, &item, &[]).unwrap();
    for part in bytes.chunks(2) {
        frame::write(wire, &Item::Data, part).unwrap();
    }
}

fn finish(wire: &mut Vec<u8>) {
    frame::write(
        wire,
        &Item::Copied {
            unread: None,
            writer: None,
        },
        &[],
    )
    .unwrap();
}

fn copy_record(
    copy: &mut Memory,
    mut respond: impl FnMut(&[u8]) -> Vec<u8>,
    delays: &mut Vec<Duration>,
) -> Result<(), String> {
    let mut requests = 0;
    let request = |progress: &mut (dyn FnMut() + Send)| {
        requests += 1;
        let reply = |held: &[u8]| Ok(std::io::Cursor::new(respond(held)));
        match transfer(copy, progress, reply) {
            Ok(result) => result.map(Attempt::Done),
            Err(Unanswered::Unreached(reason)) => Ok(Attempt::Cut {
                reason,
                at: requests,
            }),
            Err(Unanswered::Failed(reason)) => Err(reason),
        }
    };
    let result = retry::run(request, |_, delay, _| delays.push(delay))?;
    match result {
        Attempt::Done(_) => Ok(()),
        Attempt::Cut { reason, at } => Err(format!("request {at}: {reason}")),
    }
}

#[test]
fn retry_at_every_byte_boundary() {
    let files = [
        ("a", b"one".as_slice()),
        ("b", b"two"),
        ("record.json", b"{}"),
    ];
    let mut full = Vec::new();
    let ends = files.map(|(name, bytes)| {
        file(&mut full, name, bytes);
        full.len()
    });
    finish(&mut full);

    for cut in 0..full.len() {
        let mut copy = Memory::default();
        let mut first = Some(full[..cut].to_vec());
        let mut delays = Vec::new();
        let respond = |held: &[u8]| {
            if let Some(prefix) = first.take() {
                assert_eq!(held, b"");
                return prefix;
            }
            // Even if its last byte arrived, record.json waits for the closing frame.
            let complete = ends[..2].iter().filter(|end| **end <= cut).count();
            let held = decode_held(held).unwrap();
            assert_eq!(held.len(), complete, "cut at {cut}");
            let source = files.map(|(name, bytes)| (PathBuf::from(name), stamp(bytes)));
            let mut missing = changes(source.into(), held);
            let mut wire = Vec::new();
            for (name, bytes) in &files[complete..] {
                assert_eq!(missing.next(), Some((PathBuf::from(name), stamp(bytes))));
                file(&mut wire, name, bytes);
            }
            assert!(missing.next().is_none());
            finish(&mut wire);
            wire
        };
        copy_record(&mut copy, respond, &mut delays).unwrap();
        assert_eq!(delays, [Duration::ZERO]);
        for (name, bytes) in files {
            assert_eq!(copy.files[Path::new(name)], bytes);
        }
    }
}

#[test]
fn refresh_resends_cleanup_before_the_outcome() {
    let names = [
        "record.json",
        "outcome.json",
        "jobs/0",
        "reaps.jsonl",
        ownership::REDO,
        ownership::FILE,
    ];
    let source = BTreeMap::from(names.map(|name| (PathBuf::from(name), stamp(b"same"))));
    let mut held = source.clone();
    held.get_mut(Path::new("jobs/0")).unwrap().modified_seconds = 2;
    let sent = changes(source, held).map(|(path, _)| path);
    let expected = [
        "jobs/0",
        "reaps.jsonl",
        ownership::FILE,
        ownership::REDO,
        "outcome.json",
    ];
    assert!(sent.eq(expected.map(PathBuf::from)));

    let mut copy = Memory::default();
    let mut wire = Vec::new();
    file(&mut wire, "record.json", b"{}");
    finish(&mut wire);
    let publish = |copy: &mut Memory, data: &[u8]| {
        transfer(copy, &mut || {}, |_| Ok(data)).unwrap().unwrap();
    };
    publish(&mut copy, &wire);
    wire.clear();
    file(&mut wire, "outcome.json", b"new");
    finish(&mut wire);
    publish(&mut copy, &wire);
    assert_eq!(copy.files[Path::new("outcome.json")], b"new");
}

#[test]
fn every_cut_of_a_refresh_keeps_the_previous_cleanup_records() {
    let mut wire = Vec::new();
    for name in [
        "reaps.jsonl",
        ownership::FILE,
        ownership::REDO,
        "outcome.json",
    ] {
        file(&mut wire, name, b"new");
    }
    finish(&mut wire);
    let mut copy = Memory::default();
    copy.files.insert("record.json".into(), b"{}".to_vec());
    for name in controller_link::record::MUTABLE {
        copy.files.insert(name.into(), b"old".to_vec());
    }
    let before = copy.files.clone();
    for cut in 0..wire.len() {
        let result = transfer(&mut copy, &mut || {}, |_| Ok(&wire[..cut]));
        assert!(matches!(result, Err(Unanswered::Unreached(_))));
        assert_eq!(copy.files, before, "cut after {cut} bytes");
    }
    for blocked in controller_link::record::MUTABLE {
        copy.files.clone_from(&before);
        copy.fail_before = Some(blocked);
        let result = transfer(&mut copy, &mut || {}, |_| Ok(wire.as_slice()));
        assert!(matches!(result, Err(Unanswered::Failed(_))));
        assert_eq!(copy.files[Path::new(blocked)], b"old");
        assert_eq!(copy.files[Path::new("reaps.jsonl")], b"old");
    }
    copy.fail_before = None;
    copy.files.clone_from(&before);
    transfer(&mut copy, &mut || {}, |_| Ok(wire.as_slice()))
        .unwrap()
        .unwrap();
    for name in controller_link::record::MUTABLE {
        assert_eq!(copy.files[Path::new(name)], b"new");
    }
}

#[test]
fn partial_and_repeated_files_do_not_reset_the_retry_delay() {
    let mut copy = Memory::default();
    let mut delays = Vec::new();
    let mut wire = Vec::new();
    file(&mut wire, "outcome.json", b"data");
    // Fail before any data, then inside a file. Only the first full copy
    // changes what the next attempt will request.
    let mut replies = [Vec::new(), wire[..wire.len() - 1].to_vec()]
        .into_iter()
        .chain(std::iter::repeat_n(wire, 7));
    let result = copy_record(&mut copy, |_| replies.next().unwrap(), &mut delays);
    assert_eq!(result.unwrap_err(), "request 9: ended before the answer");
    assert_eq!(
        delays,
        [0, 5, 0, 5, 15, 30, 60, 120].map(Duration::from_secs)
    );
}

#[test]
fn refusal_after_a_cut_preserves_files_without_publishing_the_record() {
    let mut copy = Memory::default();
    let mut wire = Vec::new();
    file(&mut wire, "a", b"ok");
    file(&mut wire, "record.json", b"{}");
    let mut cut = Some(wire.clone());
    let mut delays = Vec::new();
    let respond = |held: &[u8]| {
        if let Some(prefix) = cut.take() {
            return prefix;
        }
        assert_eq!(
            decode_held(held).unwrap(),
            BTreeMap::from([("a".into(), stamp(b"ok"))])
        );
        let refusal = Head::<Item>::Refused {
            message: "cannot copy".into(),
        };
        frame::encode(&refusal, &[]).unwrap()
    };
    assert_eq!(
        copy_record(&mut copy, respond, &mut delays).unwrap_err(),
        "cannot copy"
    );
    assert_eq!(delays, [Duration::ZERO]);
    assert!(!copy.has_record());
    assert_eq!(copy.files[Path::new("a")], b"ok");

    file(&mut wire, "unexpected", b"");
    delays.clear();
    let error = copy_record(&mut copy, |_| wire.clone(), &mut delays).unwrap_err();
    assert!(error.contains("record.json last"));
    assert_eq!(delays, Vec::<Duration>::new());
    assert!(!copy.has_record());
}
