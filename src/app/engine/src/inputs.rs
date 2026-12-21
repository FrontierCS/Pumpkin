use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::{fs, io};

use schema::sandbox::RelativePath;
use stdx::Context as _;

/// Build context directory and mounted subdirectories (directories and regular files only, with
/// UTF-8 names free of whitespace or control characters).
#[derive(Debug, Default)]
pub struct BuildContext {
    pub base: Option<Source>,
    pub mounts: BTreeMap<RelativePath, PathBuf>,
}

#[derive(Debug)]
pub struct Source {
    pub dir: PathBuf,
    pub include: Option<BTreeSet<RelativePath>>,
}

impl Source {
    pub fn all(dir: PathBuf) -> Self {
        Self { dir, include: None }
    }
}

/// Returns the deepest mount containing `path` along with the relative path beneath it.
pub fn mounted<'m, 'p, D>(
    mounts: &'m BTreeMap<RelativePath, D>,
    path: &'p str,
) -> Option<(&'m D, &'p str)> {
    let below = mounts.iter().filter_map(|(at, dir)| {
        let within = path.strip_prefix(at.as_str())?.strip_prefix('/')?;
        Some((dir, within))
    });
    below.min_by_key(|(_, within)| within.len())
}

pub const RESERVED: &[&str] = &[".pumpkin", ".git", ".jj", ".hg", ".svn", ".bzr"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Directory,
    File,
    Executable,
}

#[derive(Clone, Copy)]
pub enum Kind {
    File,
    Either,
    Directory,
}

impl Kind {
    pub fn noun(self) -> &'static str {
        match self {
            Self::Either => "regular file or directory",
            Self::File => "regular file",
            Self::Directory => "directory",
        }
    }
}

pub fn check_path(path: &RelativePath) -> Result<(), String> {
    if let Some(component) = path
        .as_str()
        .split('/')
        .find(|name| RESERVED.contains(name))
    {
        return Err(format!(
            "`{path}` names reserved metadata `{component}`: choose another input"
        ));
    }
    Ok(())
}

pub fn resolve(root: &Path, path: &RelativePath, kind: Kind) -> Result<PathBuf, String> {
    check_path(path)?;
    let below = path.as_str();
    let parents = below.match_indices('/').map(|(end, _)| &below[..end]);
    for reached in parents.chain([below]) {
        let path = root.join(reached);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let noun = kind.noun();
                return Err(format!(
                    "`{below}` doesn't exist: name a {noun} below the root that does"
                ));
            }
            Err(error) => return Err(format!("`{reached}` can't be looked up: {error}")),
        };
        if metadata.is_symlink() {
            return Err(format!(
                "`{reached}` is a symbolic link, which could lead out of the root: put what \
                     it links to there instead"
            ));
        }
        let named = match kind {
            Kind::Either => metadata.is_file() || metadata.is_dir(),
            Kind::File => metadata.is_file(),
            Kind::Directory => metadata.is_dir(),
        };
        if reached == below && !named {
            let noun = kind.noun();
            return Err(format!(
                "`{below}` is no {noun}: name a {noun} below the root"
            ));
        }
    }
    Ok(root.join(below))
}

pub fn collect(
    root: &Path,
    paths: Option<&BTreeSet<RelativePath>>,
) -> Result<BTreeMap<String, Input>, String> {
    let mut inputs = BTreeMap::new();
    match paths {
        None => children(root, "", &mut inputs)?,
        Some(paths) => {
            // Parents sort before descendants. A selected directory already covers its subtree.
            for path in paths {
                if inputs.contains_key(path.as_str()) {
                    continue;
                }
                let file = resolve(root, path, Kind::Either)?;
                let path = path.as_str();
                for (at, _) in path.match_indices('/') {
                    inputs.insert(path[..at].to_owned(), Input::Directory);
                }
                let meta = fs::symlink_metadata(&file).context(file.display())?;
                insert(&file, path.to_owned(), &meta, &mut inputs)?;
            }
        }
    }
    Ok(inputs)
}

fn children(dir: &Path, prefix: &str, inputs: &mut BTreeMap<String, Input>) -> Result<(), String> {
    for entry in fs::read_dir(dir).context(dir.display())? {
        let entry = entry.context(dir.display())?;
        let file = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(format!(
                "{} isn't named in UTF-8: name a build context's files in UTF-8",
                file.display()
            ));
        };
        if RESERVED.contains(&name) {
            continue;
        }
        if name.contains(|c: char| c.is_whitespace() || c.is_control()) {
            return Err(format!(
                "`{}` holds whitespace or a control character: name a build context's files without them",
                file.display().to_string().escape_debug()
            ));
        }
        let meta = entry.metadata().context(file.display())?;
        insert(&file, format!("{prefix}{name}"), &meta, inputs)?;
    }
    Ok(())
}

fn insert(
    file: &Path,
    path: String,
    meta: &fs::Metadata,
    inputs: &mut BTreeMap<String, Input>,
) -> Result<(), String> {
    let input = if meta.is_dir() {
        children(file, &format!("{path}/"), inputs)?;
        Input::Directory
    } else if !meta.is_file() {
        return Err(format!(
            "{} is neither a directory nor a regular file: give a build's context only those",
            file.display()
        ));
    } else if meta.permissions().mode() & 0o100 != 0 {
        Input::Executable
    } else {
        Input::File
    };
    inputs.insert(path, input);
    Ok(())
}
