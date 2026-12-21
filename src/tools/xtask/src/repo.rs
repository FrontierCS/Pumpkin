use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use stdx::Context as _;
use stdx::process::{self, Bound, Echo, Environment, Run, printed};

use crate::Result;

pub const SHIPPED: [&str; 2] = ["README.md", "docs"];
pub const UNSHIPPED: [&str; 1] = ["docs/dev"];

/// The bound of each command that xtask runs as a step, such as a check or a download, which
/// takes seconds or minutes. One that outlasts it counts as hung, and xtask kills it.
// TigerBeetle's default bound of each command that its scripts run:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L462-L469
pub const STEP_TIMEOUT: Duration = Duration::from_mins(10);

pub struct Repo<'a> {
    pub root: &'a Path,
}

impl Repo<'_> {
    pub fn command<I: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = I>) -> Command {
        // Git reads no variable of its own, such as the `GIT_DIR` that `git rebase --exec` sets,
        // and no configuration or attributes but the repository's, so a check reads the checkout
        // alike on every machine, as Git's own tests run it:
        // https://github.com/git/git/blob/73876f4861cd3d187a4682290ab75c9dccadbc56/t/test-lib.sh#L516-L517
        // https://github.com/git/git/blob/73876f4861cd3d187a4682290ab75c9dccadbc56/t/test-lib.sh#L1493-L1496
        let mut git = process::command("git", Environment::Only(&["PATH", "SUDO_UID"]));
        git.current_dir(self.root).args(args).envs([
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ATTR_NOSYSTEM", "1"),
        ]);
        git
    }

    pub fn git<I: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = I>) -> Result<String> {
        let mut git = self.command(args);
        let how = Run::new(Bound::Within(STEP_TIMEOUT), Echo::Silent);
        let output = process::run(&mut git, how).map_err(|failure| failure.to_string())?;
        let shown = process::shown(&git);
        Ok(printed(output).context(format_args!("reading what `{shown}` printed failed"))?)
    }

    pub fn read(&self, path: impl AsRef<Path>) -> Result<String> {
        let path = path.as_ref();
        let read = fs::read_to_string(self.root.join(path));
        Ok(read.context(format_args!("reading {} failed", path.display()))?)
    }

    pub fn has(&self, path: impl AsRef<Path>) -> bool {
        self.root.join(path).exists()
    }
}
