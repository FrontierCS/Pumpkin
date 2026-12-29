pub mod guides;

use std::ffi::OsString;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use process::Environment;
use stdx::Context as _;
use tempfile::TempDir;

pub const DIR: &str = ".pumpkin";

const RUNS: &str = "runs";

pub struct Workspace(PathBuf);

/// All launchers with the same pin share one executable, which can't tell by its own path whom it
/// serves.
const LAUNCHER: &str = "--launcher";

fn invocation() -> (Option<PathBuf>, impl Iterator<Item = OsString>) {
    let mut args = env::args_os().skip(1).peekable();
    let named = args.next_if(|arg| arg == LAUNCHER);
    let launcher = named.and_then(|_| args.next()).map(PathBuf::from);
    (launcher, args)
}

pub fn launcher() -> Option<PathBuf> {
    invocation().0
}

pub fn args() -> impl Iterator<Item = OsString> {
    invocation().1
}

pub fn again() -> Command {
    // `pumpkin` itself, even if its file is replaced meanwhile.
    let environment =
        Environment::Inherited("it gives each of its own children what that one needs");
    let mut command = process::command("/proc/self/exe", environment);
    // `ps` would otherwise show `/proc/self/exe`.
    if let Some(argv0) = env::args_os().next() {
        command.arg0(argv0);
    }
    if let Some(launcher) = invocation().0 {
        command.arg(LAUNCHER).arg(launcher);
    }
    command
}

pub fn runs_below(home: &Path) -> PathBuf {
    home.join(DIR).join(RUNS)
}

pub fn exe(expected: &str) -> Result<PathBuf, String> {
    let exe = env::current_exe();
    exe.map_err(|error| format!("this `pumpkin`'s executable can't be found ({error}): {expected}"))
}

pub fn shipped_docs() -> Result<Option<PathBuf>, String> {
    docs_dir()
}

fn docs_dir() -> Result<Option<PathBuf>, String> {
    let exe = env::current_exe().context("locating the installed documentation")?;
    let Some(root) = exe
        .parent()
        .filter(|bin| bin.file_name() == Some("bin".as_ref()))
        .and_then(Path::parent)
    else {
        return Ok(None);
    };
    let docs = if root.file_name() == Some(DIR.as_ref()) {
        let Some(checkout) = root.parent() else {
            return Ok(None);
        };
        let docs = checkout.join("docs");
        if !docs.try_exists().context(docs.display())? {
            return Ok(None);
        }
        docs
    } else if root.join("commit").is_file() {
        root.join("docs")
    } else {
        return Ok(None);
    };
    directory(&docs).map(Some)
}

fn directory(path: &Path) -> Result<PathBuf, String> {
    let meta = fs::symlink_metadata(path).context(path.display())?;
    if !meta.is_dir() {
        return Err(format!("{}: expected a directory", path.display()));
    }
    path.canonicalize().context(path.display())
}

fn regular(dir: &Path, path: &Path) -> Result<PathBuf, String> {
    let file = path.canonicalize().context(path.display())?;
    if !file.starts_with(dir) || !file.is_file() {
        return Err(format!(
            "{}: expected a regular file under {}",
            path.display(),
            dir.display()
        ));
    }
    Ok(file)
}

/// Where `page` of the docs, and the section that it may name after `#`, is: in the docs that ship
/// with this `pumpkin`, or else under `docs/`. A section follows in parentheses.
pub fn docs(page: &str) -> String {
    let (file, section) = match page.split_once('#') {
        Some((file, section)) => (file, Some(section)),
        None => (page, None),
    };
    let path = match docs_dir() {
        Ok(Some(dir)) => match regular(&dir, &dir.join(file)) {
            Ok(file) => file.display().to_string(),
            Err(error) => return format!("documentation unavailable ({error})"),
        },
        Ok(None) => format!("docs/{file}"),
        Err(error) => return format!("documentation unavailable ({error})"),
    };
    match section {
        Some(section) => format!("{path} (#{section})"),
        None => path,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "POSIX defines HOME, and freedesktop.org's base directory specification the others"
)]
fn person_dir(variable: &str) -> Option<PathBuf> {
    let dir = env::var_os(variable).filter(|dir| !dir.is_empty());
    dir.map(PathBuf::from)
}

pub fn home(instead: &str) -> Result<PathBuf, String> {
    person_dir("HOME").ok_or_else(|| format!("HOME is unset or empty: set it, or {instead}"))
}

pub fn runtime_dir() -> Option<PathBuf> {
    person_dir("XDG_RUNTIME_DIR")
}

pub fn cache_dir() -> Result<PathBuf, String> {
    match person_dir("XDG_CACHE_HOME").filter(|dir| dir.is_absolute()) {
        Some(dir) => Ok(dir),
        None => person_dir("HOME")
            .map(|home| home.join(".cache"))
            .ok_or_else(|| {
                "HOME is unset or empty: set it, or set XDG_CACHE_HOME to an absolute path"
                    .to_owned()
            }),
    }
}

impl Workspace {
    pub fn find() -> Result<Self, String> {
        if let Some(launcher) = invocation().0 {
            return Ok(Self(launcher.with_file_name(DIR)));
        }
        let exe = exe(&format!(
            "expected it in a workspace's `{DIR}` directory, which holds all it writes"
        ))?;
        let found = exe
            .ancestors()
            .find(|dir| dir.file_name() == Some(DIR.as_ref()));
        let Some(dir) = found else {
            return Err(format!(
                "this `pumpkin`, {}, is in no directory named `{DIR}`, which would hold all it \
                 writes: start it by its own release's launcher, `./pumpkin`, which is replaced \
                 along with `.pumpkinversion`, or run the one that `cargo xtask build` puts in a \
                 checkout's `{DIR}/bin`",
                exe.display()
            ));
        };
        Ok(Self(dir.to_owned()))
    }

    pub fn parent(&self) -> &Path {
        self.0.parent().unwrap_or(&self.0)
    }

    pub fn runs_utf8(&self) -> Result<String, String> {
        let runs = self.0.join(RUNS);
        runs.into_string().map_err(|runs| {
            format!(
                "the workspace's runs directory {} isn't UTF-8, as the commands that `pumpkin` \
                 says to run next name it: move the workspace to a UTF-8 path, or name a UTF-8 \
                 directory with `--runs`",
                runs.display()
            )
        })
    }

    pub fn tmp(&self) -> PathBuf {
        self.0.join("tmp")
    }

    pub fn scratch(&self, prefix: &str) -> Result<TempDir, String> {
        let tmp = self.tmp();
        fs::create_dir_all(&tmp).context(tmp.display())?;
        let made = tempfile::Builder::new().prefix(prefix).tempdir_in(&tmp);
        made.context(tmp.display())
    }

    pub fn controller(&self) -> PathBuf {
        self.0.join("controller")
    }

    pub fn buildkit(&self) -> PathBuf {
        self.0.join("buildkit")
    }

    pub fn provider(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

pub fn absolute_utf8(path: &str, what: &str) -> Result<String, String> {
    let absolute = std::path::absolute(path).map_err(|error| {
        format!("{what} `{path}` can't be made absolute ({error}): name it by its absolute path")
    })?;
    absolute
        .into_string()
        .map_err(|absolute| made_not_utf8(what, path, &absolute))
}

pub fn not_utf8(what: &str, path: &str, absolute: &Path) -> String {
    made_not_utf8(what, path, absolute)
}

fn made_not_utf8(what: &str, path: &str, absolute: &Path) -> String {
    format!(
        "{what} `{path}` made absolute is {}, which isn't UTF-8, as the current directory's \
         path isn't: name it by its absolute path",
        absolute.display()
    )
}
