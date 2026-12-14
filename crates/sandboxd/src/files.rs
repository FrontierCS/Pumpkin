//! Collect a whole listing before sending the first entry, so a link or other
//! unsupported node fails the request before any data goes out. The files
//! must stay unchanged during collection, as after the sandbox is frozen.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use sandboxd::driver::{Collected, Frames};
use schema::frame;
use schema::sandbox::{Entry, FromSandbox, RelativePath, Root, tree_mode};
use stdx::Context;

use crate::sys;

pub(crate) fn open_tree(path: &Path, root: Root) -> io::Result<PathBuf> {
    match root {
        Root::Kept => fs::create_dir_all(path),
        Root::New => create_new(path),
        Root::Replaced => remove(path).and_then(|()| create_new(path)),
    }?;
    Ok(path.to_owned())
}

/// Creates the directory `path` below its parents, which it creates if need be, failing if it
/// exists.
fn create_new(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => fs::create_dir_all(parent).and_then(|()| fs::create_dir(path)),
        // `/`, which exists.
        None => fs::create_dir(path),
    }
}

/// Removes whatever is at `path`, if anything is: a directory with all it holds.
fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn collect(stream: u32, dir: &Path) -> Result<Frames, String> {
    let mut entries = VecDeque::new();
    let phase = match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_file() => {
            entries.push_back(one_file(dir, &metadata)?);
            Phase::Entry
        }
        _ => Phase::Listing(vec![Directory::new(dir, None)?]),
    };
    let mut transfer = Transfer {
        stream,
        entries,
        phase,
    };
    Ok(Box::new(std::iter::from_fn(move || {
        transfer.step().transpose()
    })))
}

struct Transfer {
    stream: u32,
    entries: VecDeque<(PathBuf, Entry)>,
    phase: Phase,
}

enum Phase {
    Listing(Vec<Directory>),
    Entry,
    Data(PathBuf, io::Take<File>),
}

impl Transfer {
    fn step(&mut self) -> Result<Option<Collected>, String> {
        let stream = self.stream;
        match &mut self.phase {
            Phase::Listing(stack) => {
                list(stack, &mut self.entries)?;
                if !stack.is_empty() {
                    return Ok(Some(Collected::Listing));
                }
            }
            Phase::Data(path, file) if file.limit() != 0 => {
                return frame::encode_chunk(&FromSandbox::Data { stream }, file)
                    .map(|bytes| Some(Collected::Frame(bytes)))
                    .map_err(|why| match why.kind() {
                        io::ErrorKind::UnexpectedEof => changed(path),
                        _ => format!("{}: {why}", path.display()),
                    });
            }
            Phase::Data(path, file) => {
                // A read beyond the advertised size detects growth during transfer.
                file.set_limit(1);
                if file.read(&mut [0]).context(path.display())? != 0 {
                    return Err(changed(path));
                }
            }
            Phase::Entry => {}
        }
        self.phase = Phase::Entry;
        let Some((path, entry)) = self.entries.pop_front() else {
            return Ok(None);
        };
        if let Entry::File { size, .. } = &entry {
            let file = open(&path, *size)?;
            self.phase = Phase::Data(path, file.take(*size));
        }
        frame::encode(&FromSandbox::Entry { stream, entry }, &[])
            .map(|bytes| Some(Collected::Frame(bytes)))
            .map_err(|why| why.to_string())
    }
}

/// The regular file at `path`, as the one entry of a tree, by its name.
fn one_file(path: &Path, metadata: &fs::Metadata) -> Result<(PathBuf, Entry), String> {
    let name = path.file_name().and_then(|name| name.to_str());
    let Some(name) = name else {
        return Err(format!(
            "{} has no UTF-8 name: collect only UTF-8 names",
            path.display()
        ));
    };
    let entry = Entry::File {
        path: RelativePath::try_from(name.to_owned())?,
        size: metadata.len(),
        mode: tree_mode(metadata.permissions().mode()),
    };
    Ok((path.to_owned(), entry))
}

struct Directory {
    full: PathBuf,
    relative: Option<RelativePath>,
    names: BTreeSet<OsString>,
    reader: Option<fs::ReadDir>,
}

impl Directory {
    fn new(full: &Path, relative: Option<RelativePath>) -> Result<Self, String> {
        Ok(Self {
            full: full.to_owned(),
            relative,
            names: BTreeSet::new(),
            reader: Some(fs::read_dir(full).context(full.display())?),
        })
    }

    fn child(&self, name: OsString) -> Result<RelativePath, String> {
        let name = name.into_string().map_err(|name| {
            format!(
                "`{}` in {} is not UTF-8: collect only UTF-8 names",
                name.display(),
                self.full.display()
            )
        })?;
        RelativePath::try_from(match &self.relative {
            Some(dir) => format!("{dir}/{name}"),
            None => name,
        })
    }
}

// Count both discovery and inspection so neither a wide directory nor
// a deep tree can hold the session for the entire walk.
const LIST_BATCH: usize = 64;

fn list(
    stack: &mut Vec<Directory>,
    entries: &mut VecDeque<(PathBuf, Entry)>,
) -> Result<(), String> {
    for _ in 0..LIST_BATCH {
        let Some(dir) = stack.last_mut() else { break };
        // Close each directory before descending. Sorting as names arrive
        // avoids a whole-directory sort at the end of a batch.
        if let Some(reader) = &mut dir.reader {
            if let Some(item) = reader.next() {
                dir.names
                    .insert(item.context(dir.full.display())?.file_name());
            } else {
                dir.reader = None;
            }
            continue;
        }
        let Some(name) = dir.names.pop_first() else {
            stack.pop();
            continue;
        };
        let full = dir.full.join(&name);
        let path = dir.child(name)?;
        let metadata = fs::symlink_metadata(&full).context(full.display())?;
        let mode = tree_mode(metadata.permissions().mode());
        let entry = if metadata.is_dir() {
            stack.push(Directory::new(&full, Some(path.clone()))?);
            Entry::Dir { path, mode }
        } else if metadata.is_file() {
            Entry::File {
                path,
                size: metadata.len(),
                mode,
            }
        } else {
            return Err(format!(
                "{} is neither a directory nor a regular file: collect only those",
                full.display()
            ));
        };
        entries.push_back((full, entry));
    }
    Ok(())
}

/// Opens the file at `path` to send it, which must still be the regular file of `size` bytes
/// that was listed.
fn open(path: &Path, size: u64) -> Result<File, String> {
    let file = sys::open_regular(path, OpenOptions::new().read(true))?;
    if file.metadata().context(path.display())?.len() == size {
        Ok(file)
    } else {
        Err(changed(path))
    }
}

fn changed(path: &Path) -> String {
    format!(
        "{} changed while it was collected: freeze the sandbox first",
        path.display()
    )
}

#[test]
fn a_wide_tree_yields_before_any_entry_is_sent() -> Result<(), String> {
    let root = test_support::TestDir::new();
    let tree = root.path();
    fs::create_dir(tree.join("a")).unwrap();
    fs::write(tree.join("a/z"), []).unwrap();
    let mut expected = vec!["a".to_owned(), "a/z".to_owned()];
    for n in 0..=LIST_BATCH {
        let name = format!("b{n:04}");
        fs::write(tree.join(&name), []).unwrap();
        expected.push(name);
    }
    let mut frames = collect(7, tree)?;
    assert!(matches!(frames.next(), Some(Ok(Collected::Listing))));
    let mut paths = Vec::new();
    for part in frames {
        let Collected::Frame(bytes) = part? else {
            assert_eq!(paths.len(), 0);
            continue;
        };
        let Some((FromSandbox::Entry { stream: 7, entry }, body)) =
            frame::read(&mut bytes.as_slice()).unwrap()
        else {
            panic!("expected one entry")
        };
        assert_eq!(body, b"");
        let (Entry::Dir { path, .. } | Entry::File { path, .. }) = entry;
        paths.push(path.to_string());
    }
    assert_eq!(paths, expected);
    std::os::unix::fs::symlink("a", tree.join("z")).unwrap();
    let mut frames = collect(8, tree)?;
    assert!(matches!(frames.next(), Some(Ok(Collected::Listing))));
    for part in frames {
        match part {
            Ok(Collected::Listing) => {}
            Ok(Collected::Frame(_)) => panic!("sent a frame before checking the entire tree"),
            Err(why) => {
                assert!(why.contains(&tree.join("z").display().to_string()), "{why}");
                return Ok(());
            }
        }
    }
    panic!("the symlink must fail the collection")
}
