use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

use engine::BuildContext;
pub use engine::inputs::Input;
use engine::inputs::{self, Kind};
use lang::{Label, Loader, Plan, Problems, Recipe, SourceMap};
use recipe::Given;
use schema::ir::Image;
use schema::sandbox::RelativePath;
use schema::words::counted;
use schema::workflow::Workflow;
use stdx::terminal::Text;
use voice::show;

mod bodies;
mod build;
mod style;

pub use bodies::{Bodies, Sources};
pub use build::{BuildMode, check_targets};
pub use lang::Args;
pub use style::{Formatter, formatted, star_files};

use crate::bodies::Keeping;

pub const MARKER: &str = "PUMPKIN.star";

#[derive(Clone)]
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
    entry: String,
    reached: BTreeSet<RelativePath>,
    directories: BTreeSet<RelativePath>,
}

impl Root {
    fn find(entry: &Entry) -> Result<(Self, Label), String> {
        let path = Path::new(entry.path());
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            unreachable!("`Entry::parse` makes an entry only of a path that names a file")
        };
        let given = if dir.is_empty() { Path::new(".") } else { dir };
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
                     project, where its `//` labels start",
                    dir.display()
                ));
            };
            below.push(component);
            at = parent;
        }
        let below = below
            .into_iter()
            .rev()
            .map(|part| {
                part.to_str().ok_or_else(|| {
                    format!(
                        "the entry below {} isn't UTF-8: name its directories in UTF-8",
                        at.display()
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let label = Label::parse(&format!("//{}", below.join("/")))
            .map_err(|error| format!("the entry, below the root {}: {error}", at.display()))?;
        let mut root = Self {
            dir: at.to_owned(),
            entry: label.path().to_owned(),
            reached: BTreeSet::new(),
            directories: BTreeSet::new(),
        };
        let place = root.dir.join(MARKER);
        let marker = root.text(MARKER);
        let marker = marker.map_err(|error| format!("{}: {error}", place.display()))?;
        comments_only(&marker).map_err(|problem| format!("{}:{problem}", place.display()))?;
        Ok((root, label))
    }

    fn reach(&mut self, below: &str, kind: Kind) -> Result<PathBuf, String> {
        let below = RelativePath::try_from(below.to_owned())?;
        let path = inputs::resolve(&self.dir, &below, kind)?;
        self.reached.insert(below);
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
            mounts,
            target,
            args,
            ..
        } = declared;
        let mut problems = Vec::new();
        let path = declared.recipe.as_str();
        let (dir, within) = inputs::mounted(mounts, path).unwrap_or((context, path));
        let mut found = false;
        match self.base(declared) {
            Ok(()) => found = dir == context,
            Err(problem) => problems.push(problem),
        }
        for (at, label) in mounts {
            problems.extend(inputs::check_path(at).err());
            match task_directory(label).and_then(|path| self.reach(path, Kind::Directory)) {
                Ok(_) => found |= label == dir,
                Err(problem) => problems.push(problem),
            }
        }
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

    fn base(&mut self, recipe: &Recipe) -> Result<(), String> {
        let context = task_directory(&recipe.context)?;
        let Some(paths) = &recipe.include else {
            self.reach(context, Kind::Directory)?;
            return Ok(());
        };
        let base = RelativePath::try_from(context.to_owned())?;
        inputs::resolve(&self.dir, &base, Kind::Directory)?;
        for path in paths {
            if recipe.mounts.contains_key(path)
                || inputs::mounted(&recipe.mounts, path.as_str()).is_some()
            {
                return Err(format!("`{path}` is mounted: omit it from `include`"));
            }
            self.reach(base.join(path).as_str(), Kind::Either)?;
        }
        // A Dockerfile in a mount can leave the base empty on the controller.
        self.directories.insert(base);
        Ok(())
    }

    fn inputs(&self) -> Result<BTreeMap<String, Input>, String> {
        let mut files = inputs::collect(&self.dir, Some(&self.reached))?;
        for dir in &self.directories {
            files.insert(dir.as_str().to_owned(), Input::Directory);
        }
        Ok(files)
    }

    fn build_context(&self, recipe: &Recipe) -> Result<BuildContext, String> {
        let dir = |label: &Label| task_directory(label).map(|path| self.dir.join(path));
        let mounts = recipe
            .mounts
            .iter()
            .map(|(at, label)| Ok((at.clone(), dir(label)?)))
            .collect::<Result<_, String>>()?;
        let mut include = recipe.include.clone();
        if let Some(paths) = &mut include
            && inputs::mounted(&recipe.mounts, recipe.recipe.as_str()).is_none()
        {
            paths.insert(recipe.recipe.clone());
        }
        Ok(BuildContext {
            base: Some(inputs::Source {
                dir: dir(&recipe.context)?,
                include,
            }),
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
            "{number}:{column}: this pumpkin reads only comments in `{MARKER}`: the project \
             may need a newer pumpkin"
        ));
    }
    Ok(())
}

pub struct Reach {
    pub root: PathBuf,
    pub entry: String,
    pub inputs: BTreeMap<String, Input>,
    pub workflow: Workflow,
}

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
                entry: root.entry.clone(),
                inputs: root.inputs()?,
                workflow,
            }))
        },
    )
}

pub struct Checked {
    pub lint: Result<(), Problems>,
    pub plan: Plan,
    pub workflow: Workflow,
    pub source_map: SourceMap,
}

pub fn check<T: Send>(
    entry: &Entry,
    args: &Args,
    formatter: &Formatter,
    then: impl FnOnce(Checked) -> T + Send,
) -> Result<Result<T, Problems>, String> {
    evaluated(
        entry,
        args,
        |Task {
             images: TaskImages { plan, .. },
             workflow,
             source_map,
         }| {
            let lint = plan.lint(|label, text| {
                let linted = style::lint(formatter, text);
                linted.map_err(|error| format!("linting `{}` failed: {error}", label.path()))
            })?;
            Ok(Ok(then(Checked {
                lint,
                plan,
                workflow,
                source_map,
            })))
        },
    )
}

type Tags = BTreeMap<Image, String>;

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
    stdx::on_stack("evaluation", lang::STACK_BYTES, evaluate)
        .map_err(|error| format!("a thread to evaluate the task on can't be started: {error}"))
}

pub fn arg_flags(args: &Args) -> impl Iterator<Item = String> {
    let flags = args
        .iter()
        .map(|(name, value)| ["--arg".to_owned(), format!("{name}={value}")]);
    flags.flatten()
}

pub fn problems(entry: &Entry, problems: &Problems) -> String {
    show(&Text::escaped(&format!("{problems}\n")));
    let count = counted(problems.count(), "problem");
    format!("{entry}: the task has {count}")
}
