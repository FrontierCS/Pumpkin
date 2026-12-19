//! A task as `pumpkin` reads it: evaluated, its images built, its bodies called, and its files
//! formatted.
//!
//! A task's files are below its root, the nearest directory that holds [`MARKER`]. Its paths
//! resolve there without following symbolic links, and [`reached`] keeps those that a controller
//! needs to reproduce the task. Only the standard library catalog can supply a `@pumpkin//`
//! source. [`checked`] evaluates a task with `lang` and checks it, and its [`TaskImages`] build its
//! images. [`bodies`] gives the runtime the workflow's bodies, and [`style`] formats and lints
//! `.star` files with the formatter beside `pumpkin`.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io, iter};

use engine::BuildContext;
use lang::{Label, Loader, Plan, Problems, Recipe, SourceMap};
use recipe::Given;
use schema::ir::Image;
use schema::words::counted;
use schema::workflow::Workflow;
use stdx::terminal::Text;
use voice::show;

pub mod bodies;
mod build;
pub mod style;

pub use build::BuildMode;
/// A task's args, which its evaluation and its bodies take, so that a crate that sends a task
/// needs no `lang` of its own.
pub use lang::Args;

use crate::bodies::{Keeping, Sources};
use crate::style::Formatter;

/// The file at a task's root, where its `//` labels start.
pub const MARKER: &str = "PUMPKIN.star";

#[derive(Clone)]
/// A task's entry file, as the operator named it: a path whose name ends in `.star`.
pub struct Entry(String);

impl Entry {
    pub fn parse(path: String) -> Result<Self, String> {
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

    pub fn path(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

struct Root {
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
        let line = line.trim_suffix('\r');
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

pub struct Reach {
    pub root: PathBuf,
    pub paths: BTreeSet<String>,
    pub workflow: Workflow,
}

/// Collects the paths a controller needs to reproduce the task's workspace.
pub fn reached(entry: &Entry, args: &Args) -> Result<Result<Reach, Problems>, String> {
    evaluated(
        entry,
        args,
        |Task {
             images: TaskImages { root, .. },
             workflow,
             ..
         }| {
            Ok(Ok(Reach {
                root: root.dir.clone(),
                paths: root.reached.clone(),
                workflow,
            }))
        },
    )
}

pub struct Checked {
    pub lint: Result<(), Problems>,
    pub workflow: Workflow,
    pub source_map: SourceMap,
}

/// Returns the workflow even when lint finds problems so the caller can also report
/// configuration errors.
pub fn check(
    entry: &Entry,
    args: &Args,
    formatter: &Formatter,
) -> Result<Result<Checked, Problems>, String> {
    evaluated(
        entry,
        args,
        |Task {
             images: TaskImages { plan, .. },
             workflow,
             source_map,
         }| {
            let lint = plan.lint(|label, text| {
                let linted = formatter.lint(text);
                linted.map_err(|error| format!("linting `{}` failed: {error}", label.path()))
            })?;
            Ok(Ok(Checked {
                lint,
                workflow,
                source_map,
            }))
        },
    )
}

/// An engine tag for each image the task built or found in the cache.
pub(crate) type Tags = BTreeMap<Image, String>;

pub struct Task<'r> {
    pub workflow: Workflow,
    pub source_map: SourceMap,
    pub images: TaskImages<'r>,
}

pub struct TaskImages<'r> {
    root: &'r Root,
    plan: Plan,
    sources: Sources,
}

/// Evaluates and checks the task of `entry` with `args`, then gives it to `then`.
///
/// The outer error is a failure outside the task, such as a file that can't be read; the inner is
/// the task's own problems, which `then` never sees.
pub fn checked<T: Send>(
    entry: &Entry,
    args: &Args,
    then: impl FnOnce(Task<'_>) -> Result<Result<T, Problems>, String> + Send,
) -> Result<Result<T, Problems>, String> {
    evaluated(entry, args, then)
}

fn evaluated<T: Send>(
    entry: &Entry,
    args: &Args,
    then: impl FnOnce(Task<'_>) -> Result<Result<T, Problems>, String> + Send,
) -> Result<Result<T, Problems>, String> {
    let (mut root, label) = Root::find(entry)?;
    // The plan stays on the thread it was evaluated on, as what it holds can't be sent to
    // another, so `then` runs there too.
    evaluating(|| {
        let mut keeping = Keeping::new(&mut root);
        let plan = match lang::evaluate(&label, &mut keeping, args, lang::Bounds::WORKFLOW) {
            Ok(plan) => plan,
            Err(problems) => return Ok(Err(problems)),
        };
        let sources = keeping.kept();
        let (workflow, source_map) =
            match plan.check(|recipe, contexts| root.recipe(recipe, contexts)) {
                Ok(checked) => checked,
                Err(problems) => return Ok(Err(problems)),
            };
        match bodies::check(&workflow, sources, args) {
            Ok(sources) => then(Task {
                workflow,
                source_map,
                images: TaskImages {
                    root: &root,
                    plan,
                    sources,
                },
            }),
            Err(problems) => Ok(Err(problems)),
        }
    })?
}

fn evaluating<T: Send>(evaluate: impl FnOnce() -> T + Send) -> Result<T, String> {
    // A thread of its own for its stack alone: the main thread's is as large as the process's
    // limit makes it, which may be less.
    stdx::on_stack("evaluation", lang::STACK_BYTES, evaluate)
        .map_err(|error| format!("a thread to evaluate the task on can't be started: {error}"))
}

pub fn arg_flags(args: &Args) -> impl Iterator<Item = String> {
    let flags = args
        .iter()
        .map(|(name, value)| ["--arg".to_owned(), format!("{name}={value}")]);
    flags.flatten()
}

/// Says `problems`, those of the task at `entry`, and gives the line that closes them.
pub fn problems(entry: &Entry, problems: &Problems) -> String {
    // Each problem reads as its first line names its place and those after show it, so only the
    // line that closes them is said as `pumpkin`'s.
    show(&Text::escaped(&format!("{problems}\n")));
    let count = counted(problems.count(), "problem");
    format!("{entry}: the task has {count}")
}
