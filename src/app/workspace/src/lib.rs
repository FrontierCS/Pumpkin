use std::path::{Path, PathBuf};
use std::{env, fs};

use stdx::Context as _;
use tempfile::TempDir;

pub const DIR: &str = ".pumpkin";

const RUNS: &str = "runs";

pub struct Workspace(PathBuf);

pub fn runs_below(home: &Path) -> PathBuf {
    home.join(DIR).join(RUNS)
}

pub fn exe(expected: &str) -> Result<PathBuf, String> {
    let exe = env::current_exe();
    exe.map_err(|error| format!("this `pumpkin`'s executable can't be found ({error}): {expected}"))
}

/// The docs that ship with this `pumpkin`: its release's, or its checkout's in a development
/// build.
pub fn shipped_docs() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let root = exe
        .parent()
        .filter(|bin| bin.file_name() == Some("bin".as_ref()))?
        .parent()?;
    let docs = match root.file_name() == Some(DIR.as_ref()) {
        true => root.parent()?.join("docs"),
        false if root.join("commit").is_file() => root.join("docs"),
        false => return None,
    };
    docs.is_dir().then_some(docs)
}

/// Where `page` of the docs, and the section that it may name after `#`, is: in the docs that ship
/// with this `pumpkin`, or else under `docs/`. A section follows in parentheses.
pub fn docs(page: &str) -> String {
    let (file, section) = match page.split_once('#') {
        Some((file, section)) => (file, Some(section)),
        None => (page, None),
    };
    let path = match shipped_docs() {
        Some(docs) => docs.join(file).display().to_string(),
        None => format!("docs/{file}"),
    };
    match section {
        Some(section) => format!("{path} (#{section})"),
        None => path,
    }
}

pub fn home(instead: &str) -> Result<PathBuf, String> {
    let home = env::var_os("HOME").filter(|home| !home.is_empty());
    home.map(PathBuf::from)
        .ok_or_else(|| format!("HOME is unset or empty: set it, or {instead}"))
}

impl Workspace {
    pub fn at(dir: PathBuf) -> Self {
        Self(dir)
    }

    pub fn find() -> Result<Self, String> {
        if let Some(dir) = env::var_os("PUMPKIN_WORKSPACE") {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() && dir.file_name() == Some(DIR.as_ref()) {
                return Ok(Self(dir));
            }
            return Err(format!(
                "PUMPKIN_WORKSPACE must be an absolute path to a `{DIR}` directory"
            ));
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
                 writes: run the one that a repository's `./pumpkin` launches, or that `cargo \
                 xtask build` puts in a checkout's `{DIR}/bin`",
                exe.display()
            ));
        };
        Ok(Self(dir.to_owned()))
    }

    pub fn repository(&self) -> &Path {
        self.0.parent().unwrap_or(&self.0)
    }

    pub fn runs_utf8(&self) -> Result<String, String> {
        let runs = self.0.join(RUNS);
        runs.into_os_string().into_string().map_err(|runs| {
            format!(
                "the workspace's runs directory {} isn't UTF-8, as the commands that `pumpkin` \
                 says to run next name it: move the workspace to a UTF-8 path, or name a UTF-8 \
                 directory with `--runs`",
                Path::new(&runs).display()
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
        .into_os_string()
        .into_string()
        .map_err(|absolute| made_not_utf8(what, path, Path::new(&absolute)))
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
