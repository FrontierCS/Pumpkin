//! Resolve task paths below the nearest `PUMPKIN.star` without following
//! symbolic links. Keep the paths a controller needs to reproduce the task.
//! Only the standard library catalog can supply a `@pumpkin//` source.

use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io, iter};

use engine::{BuildContext, Platform, PreparedBuild};
use lang::{Args, Declared, Label, Loader, Problems, Recipe};
use recipe::Given;
use rustix::process::{Resource, getrlimit, setrlimit};
use schema::workflow::Workflow;
use stdx::Context as _;

mod build;

pub(crate) use build::{BuildMode, build};

use crate::bodies;
use crate::style::Formatter;

/// The file at a task's root, where its `//` labels start.
pub(crate) const MARKER: &str = "PUMPKIN.star";

#[derive(Clone)]
/// A task's entry file, as the operator named it: a path whose name ends in `.star`.
pub(crate) struct Entry(String);

impl Entry {
    pub(crate) fn parse(path: String) -> Result<Self, String> {
        let star = Path::new(&path)
            .file_name()
            .is_some_and(|name| name.as_bytes().ends_with(b".star"));
        if !star {
            return Err(format!(
                "`{path}` names no `.star` file: name a task's entry file, whose name ends in \
                 `.star`"
            ));
        }
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub(crate) struct Root {
    dir: PathBuf,
    reached: BTreeSet<String>,
}

#[derive(Clone, Copy)]
enum Kind {
    File,
    Directory,
}

impl Kind {
    fn noun(self) -> &'static str {
        match self {
            Self::File => "regular file",
            Self::Directory => "directory",
        }
    }
}

impl Root {
    fn find(entry: &Entry) -> Result<(Self, Label), String> {
        let path = Path::new(entry.path());
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            unreachable!("`Entry::parse` makes an entry only of a path that names a file")
        };
        let given = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let dir = fs::canonicalize(given).map_err(|error| {
            format!(
                "the entry's directory {} can't be found ({error}): name the entry by a path \
                 that exists",
                given.display()
            )
        })?;
        let mut below = vec![name];
        let mut at = dir.as_path();
        loop {
            let marker = at.join(MARKER);
            // A directory of the marker's name marks nothing; anything else marks the root, and is
            // refused there unless it is the file.
            match fs::symlink_metadata(&marker) {
                Ok(metadata) => {
                    if !metadata.is_dir() {
                        break;
                    }
                }
                Err(error) => {
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(format!("{} can't be looked up: {error}", marker.display()));
                    }
                }
            }
            let (Some(parent), Some(component)) = (at.parent(), at.file_name()) else {
                return Err(format!(
                    "no directory at or above {} holds `{MARKER}`: put one at the root of the \
                     task's repository, where its `//` labels start",
                    dir.display()
                ));
            };
            below.push(component);
            at = parent;
        }
        let mut root = Self {
            dir: at.to_owned(),
            reached: BTreeSet::new(),
        };
        // A component that isn't UTF-8 is no label's, as the label's parse then says.
        let below: Vec<_> = below
            .iter()
            .rev()
            .map(|part| part.to_string_lossy())
            .collect();
        let label = Label::parse(&format!("//{}", below.join("/"))).map_err(|error| {
            format!("the entry, below the root {}: {error}", root.dir.display())
        })?;
        let place = root.dir.join(MARKER);
        let marker = root.text(MARKER);
        let marker = marker.map_err(|error| format!("{}: {error}", place.display()))?;
        comments_only(&marker).map_err(|problem| format!("{}:{problem}", place.display()))?;
        Ok((root, label))
    }

    fn reach(&mut self, below: &str, kind: Kind) -> Result<PathBuf, String> {
        let mut path = self.dir.clone();
        let mut reached = String::new();
        let mut components = below.split('/').peekable();
        while let Some(component) = components.next() {
            path.push(component);
            if !reached.is_empty() {
                reached.push('/');
            }
            reached.push_str(component);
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
                Kind::File => metadata.is_file(),
                Kind::Directory => metadata.is_dir(),
            };
            if components.peek().is_none() && !named {
                let noun = kind.noun();
                return Err(format!(
                    "`{below}` is no {noun}: name a {noun} below the root"
                ));
            }
        }
        self.reached.insert(below.to_owned());
        Ok(path)
    }

    fn bytes(&mut self, below: &str) -> Result<Vec<u8>, String> {
        let path = self.reach(below, Kind::File)?;
        fs::read(&path).map_err(|error| format!("`{below}` can't be read: {error}"))
    }

    fn text(&mut self, below: &str) -> Result<String, String> {
        let bytes = self.bytes(below)?;
        String::from_utf8(bytes)
            .map_err(|error| format!("`{below}` isn't UTF-8 ({error}): write it in UTF-8"))
    }

    fn recipe(&mut self, declared: &Recipe, contexts: &[&str]) -> Vec<String> {
        let Recipe {
            context,
            recipe: _,
            mounts,
            target,
            args,
            repository: _,
        } = declared;
        let mut problems = Vec::new();
        let path = declared.recipe.as_str();
        let (dir, within) = engine::mounted(mounts, path).unwrap_or((context, path));
        let mut found = false;
        for label in iter::once(context).chain(mounts.values()) {
            match task_directory(label).and_then(|path| self.reach(path, Kind::Directory)) {
                Ok(_) => found |= label == dir,
                Err(problem) => problems.push(problem),
            }
        }
        // A recipe in a directory that wasn't found has that problem already.
        if found {
            let given = Given {
                target: target.clone(),
                args: args.clone(),
                contexts: (contexts.iter())
                    .map(|name| ((*name).to_owned(), ()))
                    .collect(),
            };
            let path = format!("{}/{within}", dir.path());
            let checked = self
                .bytes(&path)
                .and_then(|text| recipe::check(&path, &text, &given));
            problems.extend(checked.err());
        }
        problems
    }

    fn prepare(
        &self,
        declared: &Declared<'_, PreparedBuild>,
        platform: Option<&Platform>,
    ) -> Result<PreparedBuild, String> {
        let Declared {
            recipe,
            ref contexts,
        } = *declared;
        let context = self.build_context(recipe)?;
        let given = Given {
            target: recipe.target.clone(),
            args: recipe.args.clone(),
            contexts: contexts
                .iter()
                .map(|(name, parent)| ((*name).to_owned(), parent.tag()))
                .collect(),
        };
        let file = engine::Recipe::File(recipe.recipe.clone());
        PreparedBuild::prepare(&context, &file, &given, &recipe.repository, platform)
    }

    fn build_context(&self, recipe: &Recipe) -> Result<BuildContext, String> {
        let dir = |label: &Label| task_directory(label).map(|path| self.dir.join(path));
        let mounts = recipe
            .mounts
            .iter()
            .map(|(at, label)| Ok((at.clone(), dir(label)?)))
            .collect::<Result<_, String>>()?;
        Ok(BuildContext {
            dir: Some(dir(&recipe.context)?),
            mounts,
        })
    }
}

const STANDARD_LIBRARY: &[(&str, &str)] = &[];

impl Loader for Root {
    fn load(&mut self, label: &Label) -> Result<String, String> {
        match label.root() {
            lang::Root::Task => self.text(label.path()),
            lang::Root::Library => STANDARD_LIBRARY
                .iter()
                .find(|(path, _)| *path == label.path())
                .map(|(_, text)| (*text).to_owned())
                .ok_or_else(|| not_in_library(label, Kind::File)),
        }
    }
}

fn task_directory(label: &Label) -> Result<&str, String> {
    match label.root() {
        lang::Root::Task => Ok(label.path()),
        lang::Root::Library => Err(not_in_library(label, Kind::Directory)),
    }
}

fn not_in_library(label: &Label, kind: Kind) -> String {
    let noun = kind.noun();
    format!(
        "`{label}` names no {noun} of the standard library: use a `//` label for a {noun} in the task"
    )
}

fn comments_only(text: &str) -> Result<(), String> {
    for (number, line) in (1..).zip(text.split('\n')) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let content = line.trim_start_matches([' ', '\t']);
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        let column = line.chars().count() - content.chars().count() + 1;
        return Err(format!(
            "{number}:{column}: this pumpkin reads only comments in `{MARKER}`: the repository \
             may need a newer pumpkin"
        ));
    }
    Ok(())
}

pub(crate) struct Reach {
    pub(crate) root: PathBuf,
    pub(crate) paths: BTreeSet<String>,
    pub(crate) workflow: Workflow,
}

/// Collects the paths a controller needs to reproduce the task's workspace.
pub(crate) fn reached(entry: &Entry, args: &Args) -> Result<Result<Reach, Problems>, String> {
    Ok(entry.checked(args)?.map(|task| {
        let root = task.files;
        Reach {
            root: root.dir,
            paths: root.reached,
            workflow: task.workflow,
        }
    }))
}

pub(crate) struct Checked {
    pub(crate) lint: Result<(), Problems>,
    pub(crate) task: Task,
}

/// Returns the workflow even when lint finds problems so the caller can also report
/// configuration errors.
pub(crate) fn check(
    entry: &Entry,
    args: &Args,
    formatter: &Formatter,
) -> Result<Result<Checked, Problems>, String> {
    let task = match entry.checked(args)? {
        Ok(task) => task,
        Err(problems) => return Ok(Err(problems)),
    };
    let lint = task.plan.lint(|label, text| {
        formatter
            .lint(text)
            .map_err(|error| format!("linting `{}` failed: {error}", label.path()))
    })?;
    Ok(Ok(Checked { lint, task }))
}

pub(crate) type Task = bodies::Task<Root>;
pub(crate) type Assigned = bodies::Task<Root, placement::Placed>;

impl Entry {
    pub(crate) fn checked(&self, args: &Args) -> Result<Result<Task, Problems>, String> {
        let (root, label) = Root::find(self)?;
        evaluation_stack()?;
        bodies::load(root, &label, args, Root::recipe)
    }
}

// All entry points evaluate on the main thread, whose stack Linux grows up to this limit.
fn evaluation_stack() -> Result<(), String> {
    const NEEDED: u64 = lang::STACK_BYTES as u64;
    let mut limit = getrlimit(Resource::Stack);
    if let Some(hard) = limit.maximum
        && hard < NEEDED
    {
        return Err(format!(
            "raise the hard stack limit from {hard} to at least {NEEDED} bytes to evaluate tasks"
        ));
    }
    if limit.current.is_some_and(|soft| soft < NEEDED) {
        limit.current = Some(NEEDED);
        setrlimit(Resource::Stack, limit).context(format_args!(
            "raising the stack limit to {NEEDED} bytes for task evaluation failed"
        ))?;
    }
    Ok(())
}
