use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use controller_link::record::{self, Destination, Entries, Received, Source, Stamp};
use controller_link::retry::{self, Attempt};
use controller_link::stream::{self, Unanswered};
use schema::frame;
use schema::ir::Mode;
use schema::sandbox::tree_mode;
use serde_json::{Value, json};

fn stamp(bytes: &[u8]) -> Stamp {
    Stamp {
        size_bytes: bytes.len() as u64,
        modified_seconds: 1,
    }
}

fn files(files: &[(&str, &[u8])]) -> BTreeMap<PathBuf, Vec<u8>> {
    let files = files
        .iter()
        .map(|(name, bytes)| (name.into(), bytes.to_vec()));
    files.collect()
}

/// A controller's record whose driver has let go of it.
#[derive(Default)]
struct Run {
    files: BTreeMap<PathBuf, Vec<u8>>,
    unreadable: bool,
    opened: RefCell<Vec<PathBuf>>,
}

impl Run {
    fn of(named: &[(&str, &[u8])]) -> Self {
        Self {
            files: files(named),
            ..Self::default()
        }
    }

    fn set(&mut self, name: &str, bytes: &[u8]) {
        self.files.insert(name.into(), bytes.to_vec());
    }

    /// What `serve` sends to a copy that holds `held`.
    fn wire(&self, held: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        record::send(&mut wire, self, held).unwrap();
        wire
    }

    fn opened(&self) -> Vec<PathBuf> {
        self.opened.take()
    }
}

impl Source for Run {
    type File = Cursor<Vec<u8>>;

    fn root(&self) -> &Path {
        Path::new("/runs/run")
    }

    fn entries(&self) -> Result<Entries, String> {
        let files = self
            .files
            .iter()
            .map(|(name, bytes)| (name.clone(), stamp(bytes)));
        Ok(Entries {
            files: files.collect(),
            ..Entries::default()
        })
    }

    fn readable(&self) -> bool {
        !self.unreadable
    }

    fn open(&self, name: &Path, held: Stamp) -> Result<(Self::File, Mode), String> {
        self.opened.borrow_mut().push(name.to_owned());
        let bytes = &self.files[name];
        assert_eq!(
            stamp(bytes),
            held,
            "the copy opens a file with the stamp it listed it with"
        );
        Ok((Cursor::new(bytes.clone()), tree_mode(0o644)))
    }

    fn verify(&self, _: &Path, _: &Self::File, _: Stamp) -> Result<(), String> {
        Ok(())
    }

    fn writer(&self) -> Option<String> {
        None
    }
}

/// A client's copy, which notes the files it places in turn.
#[derive(Default)]
struct Copy {
    files: BTreeMap<PathBuf, Vec<u8>>,
    placed: Vec<PathBuf>,
    fail_before: Option<&'static str>,
}

impl Destination for Copy {
    type File = Vec<u8>;

    fn held(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (path, bytes) in &self.files {
            serde_json::to_writer(&mut body, &(path.as_os_str(), stamp(bytes))).unwrap();
        }
        body
    }

    fn directory(&mut self, _: &Path) -> Result<(), String> {
        Ok(())
    }

    fn create(&mut self) -> Result<Self::File, String> {
        Ok(Vec::new())
    }

    fn place(
        &mut self,
        path: &Path,
        file: Self::File,
        declared: Stamp,
        mode: Mode,
    ) -> Result<Option<Stamp>, String> {
        assert_eq!(mode.bits(), 0o644, "the copy keeps the file's mode");
        assert_eq!(
            declared,
            stamp(&file),
            "the copy declares the stamp of the bytes it writes"
        );
        if self.fail_before.is_some_and(|name| path == Path::new(name)) {
            return Err(format!("interrupted before replacing {}", path.display()));
        }
        self.placed.push(path.to_owned());
        let previous = self.files.insert(path.to_owned(), file);
        Ok(previous.map(|old| stamp(&old)))
    }

    fn has_record(&self) -> bool {
        self.files.contains_key(Path::new("record.json"))
    }
}

/// The frame that ends a copy that came whole.
fn closing() -> Vec<u8> {
    let copied = json!({"type": "copied", "unread": null, "writer": null});
    frame::encode(&copied, &[]).unwrap()
}

/// Copies as `pumpkin` does, asking again after a cut. `respond` answers each request, given
/// what the copy holds. `delays` gets each pause before asking again.
fn copy_record(
    copy: &mut Copy,
    mut respond: impl FnMut(&[u8]) -> Vec<u8>,
    delays: &mut Vec<Duration>,
) -> Result<Received, String> {
    let mut requests = 0;
    let request = |progress: &mut (dyn FnMut() + Send)| {
        requests += 1;
        let reply = |held: &[u8]| Ok(Cursor::new(respond(held)));
        match record::transfer(copy, progress, reply) {
            Ok(result) => result.map(Attempt::Done),
            Err(Unanswered::Unreached(reason)) => Ok(Attempt::Cut {
                reason,
                at: requests,
            }),
            Err(Unanswered::Failed(reason)) => Err(reason),
        }
    };
    match retry::run(request, |_, delay, _| delays.push(delay))? {
        Attempt::Done(received) => Ok(received),
        Attempt::Cut { reason, at } => Err(format!("request {at}: {reason}")),
    }
}

/// The names that a copy's request says it holds.
fn held_names(held: &[u8]) -> BTreeSet<PathBuf> {
    let held = serde_json::Deserializer::from_slice(held).into_iter::<(OsString, Stamp)>();
    held.map(|entry| PathBuf::from(entry.unwrap().0)).collect()
}

/// Where in `wire` each file's last byte ends, by the file's name.
fn file_ends(wire: &[u8]) -> Vec<(PathBuf, usize)> {
    let mut input = wire;
    let mut ends = Vec::new();
    let mut open: Option<(PathBuf, u64)> = None;
    while let Some((head, body)) = frame::read::<Value>(&mut input).unwrap() {
        let at = wire.len() - input.len();
        let left = match head["type"].as_str().unwrap() {
            "file" => {
                let path = serde_json::from_value::<OsString>(head["path"].clone()).unwrap();
                open = Some((path.into(), head["stamp"]["size_bytes"].as_u64().unwrap()));
                open.as_ref().unwrap().1
            }
            "data" => {
                let (_, left) = open.as_mut().unwrap();
                *left -= body.len() as u64;
                *left
            }
            _ => continue,
        };
        if left == 0 {
            ends.push((open.take().unwrap().0, at));
        }
    }
    ends
}

#[test]
fn a_cut_at_any_byte_resumes_from_the_files_that_came_whole() {
    let run = Run::of(&[("a", b"one"), ("b", b"two"), ("record.json", b"{}")]);
    let full = run.wire(b"");
    let ends = file_ends(&full);
    assert_eq!(ends.len(), run.files.len());
    for cut in 0..full.len() {
        let mut copy = Copy::default();
        let mut first = Some(full[..cut].to_vec());
        let mut delays = Vec::new();
        let respond = |held: &[u8]| {
            if let Some(prefix) = first.take() {
                return prefix;
            }
            // Only the files that came whole, and never record.json, which waits for the end.
            let whole = ends
                .iter()
                .filter(|(name, end)| *end <= cut && name != Path::new("record.json"));
            let whole: BTreeSet<PathBuf> = whole.map(|(name, _)| name.clone()).collect();
            assert_eq!(held_names(held), whole, "cut at {cut}");
            run.wire(held)
        };
        copy_record(&mut copy, respond, &mut delays).unwrap();
        assert_eq!(delays, [Duration::ZERO], "cut at {cut}");
        assert_eq!(copy.files, run.files, "cut at {cut}");
        // A file is sent again only if it didn't come whole, and record.json comes last.
        let mut placed = copy.placed.clone();
        assert_eq!(placed.last().unwrap(), Path::new("record.json"));
        placed.sort();
        placed.dedup();
        assert_eq!(placed.len(), copy.placed.len(), "cut at {cut}");
    }
}

#[test]
fn a_refresh_sends_the_mutable_files_again_and_places_them_last() {
    let mut run = Run::of(&[
        ("record.json", b"{}"),
        ("jobs/0/out", b"out"),
        ("reaps.jsonl", b"one\n"),
        ("outcome.json", b"{}"),
    ]);
    let mut copy = Copy::default();
    copy_record(&mut copy, |held| run.wire(held), &mut Vec::new()).unwrap();
    let sent = ["jobs/0/out", "reaps.jsonl", "outcome.json", "record.json"];
    assert_eq!(run.opened(), sent.map(PathBuf::from));
    assert_eq!(copy.placed, sent.map(PathBuf::from));

    run.set("jobs/0/out", b"changed");
    run.set("reaps.jsonl", b"one\ntwo\n");
    copy.placed.clear();
    copy_record(&mut copy, |held| run.wire(held), &mut Vec::new()).unwrap();
    let sent = ["jobs/0/out", "reaps.jsonl", "outcome.json"];
    assert_eq!(run.opened(), sent.map(PathBuf::from));
    assert_eq!(copy.placed, sent.map(PathBuf::from));
    assert_eq!(copy.files, run.files);
}

#[test]
fn every_cut_of_a_refresh_keeps_the_previous_mutable_files() {
    let run = Run::of(&[
        ("record.json", b"{}"),
        ("reaps.jsonl", b"new"),
        ("outcome.json", b"new"),
    ]);
    let mut copy = Copy {
        files: files(&[
            ("record.json", b"{}"),
            ("reaps.jsonl", b"old"),
            ("outcome.json", b"old"),
        ]),
        ..Copy::default()
    };
    let wire = run.wire(&copy.held());
    let before = copy.files.clone();
    for cut in 0..wire.len() {
        let result = record::transfer(&mut copy, &mut || {}, |_| Ok(&wire[..cut]));
        assert!(matches!(result, Err(Unanswered::Unreached(_))));
        assert_eq!(copy.files, before, "cut after {cut} bytes");
    }
    for blocked in record::Mutable::ALL.map(record::Mutable::name) {
        copy.files.clone_from(&before);
        copy.fail_before = Some(blocked);
        let result = record::transfer(&mut copy, &mut || {}, |_| Ok(wire.as_slice()));
        assert!(matches!(result, Err(Unanswered::Failed(_))));
        assert_eq!(copy.files[Path::new(blocked)], b"old");
        assert_eq!(copy.files[Path::new("outcome.json")], b"old");
    }
    copy.fail_before = None;
    copy.files.clone_from(&before);
    let received = record::transfer(&mut copy, &mut || {}, |_| Ok(wire.as_slice()));
    assert!(matches!(received, Ok(Ok(_))));
    assert_eq!(copy.files, run.files);
}

#[test]
fn partial_and_repeated_files_do_not_reset_the_retry_delay() {
    let both = Run::of(&[("outcome.json", b"data"), ("record.json", b"{}")]).wire(b"");
    let marker = Run::of(&[("record.json", b"{}")]).wire(b"");
    assert!(marker.ends_with(&closing()));
    // The outcome comes whole, then the link ends.
    let wire = both[..both.len() - marker.len()].to_vec();
    let mut copy = Copy::default();
    let mut delays = Vec::new();
    // Fail before any data, then inside the file. Only the first whole file changes what the
    // next attempt asks for.
    let mut replies = [Vec::new(), wire[..wire.len() - 1].to_vec()]
        .into_iter()
        .chain(std::iter::repeat_n(wire, 7));
    let result = copy_record(&mut copy, |_| replies.next().unwrap(), &mut delays);
    assert_eq!(result.err().unwrap(), "request 9: ended before the answer");
    assert_eq!(
        delays,
        [0, 5, 0, 5, 15, 30, 60, 120].map(Duration::from_secs)
    );
}

#[test]
fn a_refusal_after_a_cut_keeps_the_whole_files_but_not_the_record() {
    let run = Run::of(&[("a", b"ok"), ("record.json", b"{}")]);
    let full = run.wire(b"");
    let mut copy = Copy::default();
    let mut cut = Some(full[..full.len() - 1].to_vec());
    let mut delays = Vec::new();
    let respond = |_: &[u8]| {
        cut.take().unwrap_or_else(|| {
            let mut refused = Vec::new();
            stream::refuse(&mut refused, "cannot copy".to_owned()).unwrap();
            refused
        })
    };
    let refused = copy_record(&mut copy, respond, &mut delays);
    assert_eq!(refused.err().unwrap(), "cannot copy");
    assert_eq!(delays, [Duration::ZERO]);
    assert_eq!(copy.files, files(&[("a", b"ok")]));

    let mut wire = full[..full.len() - closing().len()].to_vec();
    frame::write(&mut wire, &json!({"type": "data"}), &[]).unwrap();
    delays.clear();
    let error = copy_record(&mut copy, |_| wire.clone(), &mut delays)
        .err()
        .unwrap();
    assert!(error.contains("record.json last"), "{error}");
    assert_eq!(delays, Vec::<Duration>::new());
    assert!(!copy.has_record());
}

#[test]
fn an_acknowledgment_names_the_mutable_files_that_arrived() {
    // A lost run, with no outcome or receipts yet.
    let mut run = Run::of(&[("record.json", b"{}"), ("jobs/0/out", b"out")]);
    let mut copy = Copy::default();
    let first = copy_record(&mut copy, |held| run.wire(held), &mut Vec::new()).unwrap();
    let current = |received: &Received, run: &Run| {
        let open = |name: &Path| Ok(run.files.get(name).map(Vec::as_slice));
        received.revision.matches(open).unwrap()
    };
    assert!(current(&first, &run));
    run.set("jobs/0/out", b"changed");
    assert!(current(&first, &run));

    // A reap between the copy and its acknowledgment.
    run.set("outcome.json", br#"{"state":"failed"}"#);
    assert!(!current(&first, &run));
    run.set("reaps.jsonl", b"one\n");
    let second = copy_record(&mut copy, |held| run.wire(held), &mut Vec::new()).unwrap();
    assert!(current(&second, &run));
    assert_ne!(second.revision, first.revision);
    run.set("reaps.jsonl", b"two\n");
    assert!(!current(&second, &run));

    let sent = serde_json::to_value(&second.revision).unwrap();
    assert_eq!(
        serde_json::from_value::<record::Revision>(sent).unwrap(),
        second.revision
    );
}

#[test]
fn a_mutable_file_that_the_copy_holds_must_still_be_there() {
    let mut run = Run::of(&[("record.json", b"{}")]);
    let mut copy = Copy {
        files: files(&[("record.json", b"{}"), ("reaps.jsonl", b"one\n")]),
        ..Copy::default()
    };
    let unread = copy_record(&mut copy, |held| run.wire(held), &mut Vec::new());
    let message = unread.err().unwrap();
    assert!(
        message.starts_with("the controller's record has no reaps.jsonl"),
        "{message}"
    );

    // Another build's record may name its files otherwise.
    run.unreadable = true;
    copy_record(&mut copy, |held| run.wire(held), &mut Vec::new()).unwrap();
    assert_eq!(copy.files[Path::new("reaps.jsonl")], b"one\n");
}

// A file of several frames comes whole only with its last one, so a cut beside any frame's edge
// sends it again from its start.
#[test]
fn a_file_cut_between_its_frames_is_sent_again_whole() {
    let big: Vec<u8> = (0..2 * frame::MAX_BODY_BYTES + 7)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let run = Run::of(&[("big", &big), ("record.json", b"{}")]);
    let full = run.wire(b"");
    let ends = file_ends(&full);
    let (_, big_end) = ends
        .iter()
        .find(|(name, _)| name == Path::new("big"))
        .unwrap();
    let mut edges = Vec::new();
    let mut input = &full[..];
    while frame::read::<Value>(&mut input).unwrap().is_some() {
        edges.push(full.len() - input.len());
    }
    assert!(edges.len() > 4, "{edges:?}");
    let cuts = edges.iter().flat_map(|edge| [edge - 1, *edge, edge + 1]);
    for cut in cuts {
        let mut copy = Copy::default();
        let mut first = Some(full[..cut.min(full.len())].to_vec());
        let mut delays = Vec::new();
        let respond = |held: &[u8]| {
            if let Some(prefix) = first.take() {
                return prefix;
            }
            let whole: BTreeSet<PathBuf> = (cut >= *big_end)
                .then(|| PathBuf::from("big"))
                .into_iter()
                .collect();
            assert_eq!(held_names(held), whole, "cut at {cut}");
            run.wire(held)
        };
        copy_record(&mut copy, respond, &mut delays).unwrap();
        assert_eq!(copy.files, run.files, "cut at {cut}");
    }
}
