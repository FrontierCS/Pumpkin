use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use sandboxd::driver::{Collected, Frames};
use schema::frame::{self, MAX_BODY_BYTES};
use schema::ir::Mode;
use schema::sandbox::tree::{self, Modes};
use schema::sandbox::{
    Entry, FromSandbox, Launch, RESULT_MAX_BYTES, RelativePath, Root, dir_mode, file_mode,
};

use super::super::trees::Destination;

#[derive(Clone, Default)]
pub(super) struct Files {
    root: PathBuf,
    nodes: Rc<RefCell<Storage>>,
}

#[derive(Default)]
struct Storage {
    paths: BTreeMap<PathBuf, Node>,
    fail: bool,
}

enum Node {
    Directory(Mode),
    File(Mode, Vec<u8>),
}

impl Files {
    pub(super) fn fail_next(&self) {
        self.nodes.borrow_mut().fail = true;
    }

    pub(super) fn failed(&self) -> bool {
        !std::mem::take(&mut self.nodes.borrow_mut().fail)
    }

    fn check(&self) -> io::Result<()> {
        if std::mem::take(&mut self.nodes.borrow_mut().fail) {
            return Err(io::Error::other("the tree storage operation failed"));
        }
        Ok(())
    }

    pub(super) fn contents(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        self.nodes
            .borrow()
            .paths
            .iter()
            .filter_map(|(path, node)| match node {
                Node::Directory(_) => None,
                Node::File(_, bytes) => Some((path.clone(), bytes.clone())),
            })
            .collect()
    }

    pub(super) fn open(&self, path: &Path, policy: Root) -> io::Result<Self> {
        let nodes = &mut self.nodes.borrow_mut().paths;
        match policy {
            Root::New if nodes.contains_key(path) => {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Root::Replaced => nodes.retain(|key, _| !key.starts_with(path)),
            _ => {}
        }
        for parent in path.ancestors() {
            let node = nodes
                .entry(parent.to_owned())
                .or_insert_with(|| Node::Directory(dir_mode()));
            if matches!(node, Node::File(..)) {
                return Err(io::ErrorKind::NotADirectory.into());
            }
        }
        Ok(Self {
            root: path.to_owned(),
            nodes: self.nodes.clone(),
        })
    }

    pub(super) fn collect(&self, stream: u32, path: &Path) -> io::Result<Frames> {
        enum Part {
            Entry(Entry),
            Data(PathBuf, std::ops::Range<usize>),
        }
        let mut frames = Vec::new();
        let nodes = &self.nodes.borrow().paths;
        let file = match nodes.get(path) {
            Some(Node::File(..)) => true,
            Some(Node::Directory(_)) => false,
            None => return Err(io::ErrorKind::NotFound.into()),
        };
        for (key, node) in nodes {
            let name = if file && key == path {
                Path::new(key.file_name().ok_or(io::ErrorKind::InvalidInput)?)
            } else if key != path
                && let Ok(name) = key.strip_prefix(path)
            {
                name
            } else {
                continue;
            };
            let name = name.to_str().ok_or(io::ErrorKind::InvalidInput)?;
            let path = RelativePath::try_from(name.to_owned()).map_err(io::Error::other)?;
            let entry = match node {
                Node::Directory(mode) => Entry::Dir { path, mode: *mode },
                Node::File(mode, bytes) => Entry::File {
                    path,
                    mode: *mode,
                    size: bytes.len() as u64,
                },
            };
            frames.push(Part::Entry(entry));
            if let Node::File(_, bytes) = node {
                for start in (0..bytes.len()).step_by(MAX_BODY_BYTES) {
                    let end = bytes.len().min(start + MAX_BODY_BYTES);
                    frames.push(Part::Data(key.clone(), start..end));
                }
            }
        }
        let files = Rc::clone(&self.nodes);
        Ok(Box::new(frames.into_iter().map(move |part| {
            let frame = match part {
                Part::Entry(entry) => frame::encode(&FromSandbox::Entry { stream, entry }, &[]),
                Part::Data(key, range) => {
                    let nodes = &files.borrow().paths;
                    let data = match nodes.get(&key) {
                        Some(Node::File(_, bytes)) => bytes.get(range),
                        _ => None,
                    }
                    .ok_or_else(|| format!("{} changed during collection", key.display()))?;
                    frame::encode(&FromSandbox::Data { stream }, data)
                }
            };
            frame.map(Collected::Frame).map_err(|why| why.to_string())
        })))
    }

    pub(super) fn command_output(&mut self, launch: &Launch) -> io::Result<()> {
        let bytes = if let Some(input) = &launch.stdin {
            self.readback(Path::new(input.as_str()))
                .map_err(io::Error::other)?
        } else {
            Vec::new()
        };
        for (path, content) in [(&launch.stdout, bytes), (&launch.stderr, Vec::new())] {
            let (dir, name) = path.split_last().ok_or(io::ErrorKind::InvalidInput)?;
            let dest = Self {
                root: dir.as_str().into(),
                nodes: self.nodes.clone(),
            };
            dest.child(&name, Node::File(file_mode(), content))?;
        }
        Ok(())
    }

    fn child(&self, path: &RelativePath, node: Node) -> io::Result<PathBuf> {
        let path = self.root.join(path.as_str());
        let nodes = &mut self.nodes.borrow_mut().paths;
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if !matches!(nodes.get(parent), Some(Node::Directory(_))) {
            return Err(io::ErrorKind::NotFound.into());
        }
        match (nodes.get(&path), node) {
            (Some(Node::Directory(_)), Node::Directory(_)) => {}
            (Some(_), _) => return Err(io::ErrorKind::AlreadyExists.into()),
            (None, node) => {
                nodes.insert(path.clone(), node);
            }
        }
        Ok(path)
    }
}

impl Destination for Files {
    type Tree = Self;
    type Reader = Cursor<Vec<u8>>;

    fn directory(&mut self, path: &Path) -> Result<Self, String> {
        self.check().map_err(|why| why.to_string())?;
        self.open(path, Root::New).map_err(|why| why.to_string())
    }

    fn readback(&self, path: &Path) -> Result<Vec<u8>, String> {
        self.check().map_err(|why| why.to_string())?;
        match self.nodes.borrow().paths.get(path) {
            Some(Node::File(_, bytes)) if bytes.len() as u64 <= RESULT_MAX_BYTES + 1 => {
                Ok(bytes.clone())
            }
            Some(Node::File(..)) => Err("the collected file exceeds the readback limit".into()),
            _ => Err(format!("{} was not collected", path.display())),
        }
    }

    fn staged(&self, path: &Path) -> io::Result<Self::Reader> {
        self.check()?;
        match self.nodes.borrow_mut().paths.get_mut(path) {
            Some(Node::File(_, bytes)) => Ok(Cursor::new(std::mem::take(bytes))),
            _ => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn discard(&self, root: &Path) -> io::Result<()> {
        self.nodes
            .borrow_mut()
            .paths
            .retain(|path, _| !path.starts_with(root));
        Ok(())
    }
}

impl tree::Destination for Files {
    type File = Self;

    fn directory(&mut self, path: &RelativePath, mode: Mode, _: Modes) -> io::Result<()> {
        self.child(path, Node::Directory(mode)).map(drop)
    }

    fn file(&mut self, path: &RelativePath, mode: Mode, _: Modes) -> io::Result<Self> {
        let root = self.child(path, Node::File(mode, Vec::new()))?;
        Ok(Self {
            root,
            nodes: self.nodes.clone(),
        })
    }
}

impl Write for Files {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.check()?;
        let nodes = &mut self.nodes.borrow_mut().paths;
        let Some(Node::File(_, file)) = nodes.get_mut(&self.root) else {
            return Err(io::ErrorKind::NotFound.into());
        };
        file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
