//! The `pumpkin` command: `main` hands each parsed command to its module, and this file holds the
//! small commands. `voice` says how they speak to the person at the terminal.

use std::path::{Path, PathBuf};
use std::{env, fmt, io};

use clap::builder::StyledStr;
use engine::{BuildKit, BuildKitConfig};
use runtime::Record;
use rustix::fs::Mode;
use rustix::process::umask;
pub(crate) use schema::words::{counted, size};
use stdx::Context;
use stdx::terminal::Text;
use view::Remote as _;
use voice::{Exit, advise, next, print_painted, say, show};
use workspace::Workspace;

mod bodies;
mod cli;
mod controller;
mod deployment;
mod driver;
mod host;
mod job;
mod keydir;
mod link;
mod manifest;
mod run;
mod sandboxd;
mod serve;
mod star;
mod style;

use progress::ending::{Printed, end, follow, here};
use progress::listing::{listed_in, printed_listing, said_beside};
use reap::{ReapedRuns, STOPPING, Scope, signalled};
use run::{driver_run, run, start};

// musl's allocator is much slower than glibc's at reading a run's records, as ripgrep found of its
// own work, and mimalloc builds with a C compiler alone, where jemalloc needs `make`:
// <https://github.com/BurntSushi/ripgrep/blob/91f5d22ef48bde459d90a8c7dbeab416e97d0f2b/crates/core/main.rs#L19-L36>
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Exit {
    stdx::abort_on_panic();
    // A run reads back what its record holds, such as a payload or a call's result, and the
    // operator trusts the outcome there; a umask such as 002 would leave all of it writable by a
    // group that may have other members. So every `pumpkin` process, and each program it starts,
    // makes nothing that another user may write, as a service does under systemd's default
    // `UMask=0022`.
    let shared_write = Mode::from_raw_mode(0o022);
    let started = umask(shared_write);
    umask(started | shared_write);
    let mut args = env::args_os();
    let argv0 = args.next();
    // One executable runs as the command that its name gives. BusyBox runs the applet that its
    // `argv[0]`'s last component names. cargo-zigbuild runs as `ar` by its name, and xtask runs as
    // the musl C compiler by its name:
    // https://git.busybox.net/busybox/tree/libbb/appletlib.c?id=bd754746394a382e04d116df02547f61b2026da9#n1108
    // https://github.com/rust-cross/cargo-zigbuild/blob/5225cf45dad1dcd4466b0828b95351c645cc20e6/src/bin/cargo-zigbuild.rs#L33-L41
    let name = argv0.as_deref().map(Path::new).and_then(Path::file_name);
    let parsed = if name.is_some_and(|name| name == cli::admin::NAME) {
        cli::admin::parse(args)
    } else {
        cli::parse(args)
    };
    let done = match parsed {
        Ok(cli::Command::Run(flags)) => run(flags),
        Ok(cli::Command::Wait(flags)) => wait(flags),
        Ok(cli::Command::Ls(flags)) => ls(flags),
        Ok(cli::Command::Cancel(flags)) => cancel(flags),
        Ok(cli::Command::Reap(flags)) => reap(flags),
        Ok(cli::Command::Check(flags)) => check(flags),
        Ok(cli::Command::Fmt(flags)) => fmt(flags),
        Ok(cli::Command::View(flags)) => view(flags),
        Ok(cli::Command::Job(flags)) => job::job(flags),
        Ok(cli::Command::Driver(driver)) => driver_run(driver),
        Ok(cli::Command::Install(target)) => host::install(&target),
        Ok(cli::Command::CheckDeployment(settings)) => deployment::check(&settings),
        Ok(cli::Command::Members) => host::members(),
        Ok(cli::Command::Release) => host::release(),
        Ok(cli::Command::Active { wait }) => host::active(wait),
        Ok(cli::Command::CheckMembers(dir)) => keydir::check(&dir),
        Ok(cli::Command::Idle) => host::idle(),
        Ok(cli::Command::Serve(member)) => serve::serve(&member),
        Ok(cli::Command::Help(help)) => printed(&help.render()),
        Ok(cli::Command::Print(text)) => printed(&text),
        Err(refusal) => return usage_error(refusal),
    };
    finish(done)
}

fn printed(text: &StyledStr) -> Result<Exit, String> {
    // Styled where clap would style its own help, which it decides through anstream:
    // https://github.com/clap-rs/clap/blob/13f2db5072d600c11d8d6298e4e9ba53ffc6c1ab/clap_builder/src/output/fmt.rs#L36-L57
    let text = if voice::paint::styled(&io::stdout()) {
        text.ansi().to_string()
    } else {
        text.to_string()
    };
    // clap's own printing writes the help in many pieces. `head` can close the pipe between two of
    // them, and the next write fails. `print` writes the help in one `write_all`.
    print_painted(&text).context("printing to the standard output failed")?;
    Ok(Exit::Success)
}

/// Says `refusal` as clap words it, then the command that prints the help it breaks, and returns
/// [`Exit::Usage`], whose code is clap's for a usage error.
fn usage_error(refusal: cli::Refusal) -> Exit {
    let cli::Refusal { error, help } = refusal;
    show(&Text::escaped(&error.render().to_string()));
    say(format_args!("to read how to use it: {help}"));
    Exit::Usage
}

fn finish(done: Result<Exit, String>) -> Exit {
    match done {
        Ok(exit) => exit,
        Err(message) => {
            say(message);
            Exit::Failure
        }
    }
}

/// Who reads what a command says of a run. The operator reads it at this machine. A follower of
/// a controller's job reads it at a client: they follow the run already, and can neither open
/// this machine's paths nor change its setup.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reader {
    Operator,
    Follower,
}

impl Reader {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Follower => "follower",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [Self::Operator, Self::Follower]
            .into_iter()
            .find(|reader| reader.word() == word)
    }
}

/// The runs directory as a string, `given` or the default, and the same made absolute, which the
/// commands to run next name.
fn runs_dir(given: Option<String>) -> Result<(String, String), String> {
    if let Some(runs) = given {
        let absolute = workspace::absolute_utf8(&runs, "the runs directory")?;
        return Ok((runs, absolute));
    }
    // The workspace's path is absolute.
    let runs = default_runs()?;
    Ok((runs.clone(), runs))
}

/// The client of the controller that a command of `run` goes to, with the prefix of the run's id
/// there, given `runs` and `controller`, its flags; `None` for a run of this machine's, which
/// `--runs` or a record's path names, or with no controller in the configuration. Fails if
/// `controller` names a controller and `run` names a record's path.
fn client_of<'r>(
    run: &'r cli::RunName,
    runs: Option<&String>,
    controller: Option<config::controller::Name>,
) -> Result<Option<(config::Client, &'r str)>, String> {
    if runs.is_some() {
        return Ok(None);
    }
    match (run, controller) {
        (cli::RunName::Record(path), Some(name)) => Err(format!(
            "`{path}` is a record's path, and `--controller` names controller `{name}`, where a \
             run is named by its id: give the run's id, or leave out `--controller`"
        )),
        (cli::RunName::Record(_), None) => Ok(None),
        (cli::RunName::Prefix(prefix), name) => {
            let client = config::client(None, name.as_ref())?;
            Ok(client.map(|client| (client, prefix.as_str())))
        }
    }
}

fn wait(flags: cli::Wait) -> Result<Exit, String> {
    let cli::Wait {
        run,
        runs,
        controller,
        printed: cli::Outcome(printed),
    } = flags;
    if let Some((client, prefix)) = client_of(&run, runs.as_ref(), controller)? {
        let name = &client.controller.name;
        // A run that has ended is copied here, and is read here; any other is waited for there.
        if let Ok(record) = Record::find(&controller::copies(name)?, prefix)
            && let Some(ending) = record.ending()?
        {
            let args = here(&record, None, Some(&name.to_string()))?;
            let at = next::At::Controller(name.to_string());
            return end(&record, &ending, printed, &at, &args);
        }
        return controller::wait(&client, prefix, printed);
    }
    let (record, runs) = found(run, runs)?;
    follow(&record, "wait", &next::At::Runs(runs), printed)
}

fn cancel(flags: cli::Cancel) -> Result<Exit, String> {
    let cli::Cancel {
        run,
        runs,
        controller,
        any_member,
    } = flags;
    if let Some((client, prefix)) = client_of(&run, runs.as_ref(), controller)? {
        return controller::cancel(&client, prefix, any_member);
    }
    let (record, runs) = found(run, runs)?;
    let named = &next::At::Runs(runs);
    if signalled(&record)? {
        say(format_args!(
            "stopping run {}, recorded in {}: {STOPPING}",
            record.id(),
            record.dir().display()
        ));
    }
    let reached = Scope::Local.ended(&record)??.said(named)?;
    // Exit status reflects whether the run ended and every provider was reached.
    let ending = record.wait(|| {})?;
    end(&record, &ending, Printed::Nothing, named, record.args())?;
    if !reached {
        advise(
            "remove what it left once its provider can be reached",
            &next::reap(named),
        );
        return Ok(Exit::Partial);
    }
    Ok(Exit::Success)
}

/// Reaps ended or lost runs, leaving live runs to their drivers.
fn reap(flags: cli::Reap) -> Result<Exit, String> {
    let cli::Reap { runs, controller } = flags;
    if runs.is_none()
        && let Some(client) = config::client(None, controller.as_ref())?
    {
        return controller::reap(&client);
    }
    let (runs, absolute) = runs_dir(runs)?;
    let named = &next::At::Runs(absolute);
    let mut swept = ReapedRuns::default();
    Scope::Local.sweep(Path::new(&runs), |reaping| swept.said(reaping, named))?;
    Ok(swept.report(named))
}

fn ls(flags: cli::Ls) -> Result<Exit, String> {
    let cli::Ls {
        runs,
        controller,
        all,
        json,
        prefixes,
    } = flags;
    if runs.is_none()
        && let Some(client) = config::client(None, controller.as_ref())?
    {
        return controller::ls(&client, &prefixes, all, json);
    }
    let given = runs.is_some();
    let (runs, absolute) = runs_dir(runs)?;
    let at = next::At::Runs(absolute);
    let now = progress::now();
    let since = progress::listed_since(&prefixes, all, now);
    let (listing, unlisted) = listed_in(Path::new(&runs), given, &prefixes, since, now, &at)?;
    said_beside(&listing, &unlisted);
    printed_listing(&listing, &unlisted, &at, since, json)?;
    if !unlisted.is_empty() {
        let runs = counted(unlisted.len(), "run");
        return Err(format!("{runs} can't be listed, as said above"));
    }
    Ok(Exit::Success)
}

/// Serves the runs in the directory `flags` name, or else, with `[controllers.<name>]` in the
/// configuration, a controller's runs, until the process is stopped.
fn view(flags: cli::View) -> Result<Exit, String> {
    let cli::View {
        runs,
        controller,
        port,
    } = flags;
    let (runs, serving) = if runs.is_none()
        && let Some(client) = config::client(None, controller.as_ref())?
    {
        let viewing = controller::Viewing::reach(&client)?;
        let serving = format!("controller `{}`'s runs", viewing.name());
        (view::Runs::controller(Box::new(viewing)), serving)
    } else {
        let given = runs.is_some();
        let (runs, absolute) = runs_dir(runs)?;
        let serving = format!("the runs in {runs}");
        (view::Runs::here(runs, given, absolute), serving)
    };
    match view::view(runs, &serving, port)? {}
}

/// The time `since_epoch` after the Unix epoch, or the latest time jiff holds if that is past it.
fn utc(since_epoch: std::time::Duration) -> jiff::Timestamp {
    let at = jiff::Timestamp::UNIX_EPOCH.saturating_add(since_epoch);
    at.unwrap_or(jiff::Timestamp::MAX)
}

/// The record that `run` names, and the runs directory that the commands to run next name for it
/// ([`runs_dir`]'s second).
fn found(run: cli::RunName, runs: Option<String>) -> Result<(Record, String), String> {
    let path = match run {
        cli::RunName::Record(path) => path,
        cli::RunName::Prefix(prefix) => {
            let (dir, absolute) = runs_dir(runs)?;
            return Ok((Record::find(Path::new(&dir), &prefix)?, absolute));
        }
    };
    // A path needs no runs directory, and so no `HOME`.
    let record = Record::open(Path::new(&path))?;
    // A record's directory is absolute, and named by its id, so it has a parent; a UTF-8 one is
    // what the commands that follow rely on.
    match record.dir().parent().and_then(Path::to_str) {
        Some(runs) => {
            let runs = runs.to_owned();
            Ok((record, runs))
        }
        None => Err(workspace::not_utf8("the record", &path, record.dir())),
    }
}

fn check(flags: cli::Check) -> Result<Exit, String> {
    let cli::Check {
        entries,
        args: cli::TaskArgs(args),
        config,
    } = flags;
    let formatter = style::Formatter::beside()?;
    let settings = check_config(config.as_deref())?;
    let mut failed = Vec::new();
    for entry in &entries {
        match star::check(entry, &args, &formatter) {
            Ok(Ok(star::Checked {
                lint,
                workflow,
                source_map,
            })) => {
                let mut passed = true;
                if let Err(problems) = lint {
                    say(task_problems(entry, &problems));
                    passed = false;
                }
                if let Some((path, config)) = &settings {
                    if let Err(error) = config.upstreams.models(&workflow) {
                        say(format_args!("{entry}: {}: {error}", path.display()));
                        passed = false;
                    }
                    if let Some((execution, gateway)) = &config.local
                        && let Err(error) = run::check_placement(
                            workflow,
                            &source_map,
                            execution,
                            gateway,
                            Path::new(entry.path()),
                            path,
                        )
                    {
                        say(error);
                        passed = false;
                    }
                }
                if passed {
                    continue;
                }
            }
            Ok(Err(problems)) => say(task_problems(entry, &problems)),
            Err(error) => say(format_args!("{entry}: {error}")),
        }
        failed.push(entry);
    }
    if failed.is_empty() {
        return Ok(Exit::Success);
    }
    let mut flags = arg_flags(&args).collect::<Vec<String>>();
    if let Some(config) = &config {
        flags.extend([
            "--config".to_owned(),
            workspace::absolute_utf8(config, "the configuration")?,
        ]);
    }
    let entries: Result<Vec<String>, String> = (failed.iter())
        .map(|entry| workspace::absolute_utf8(entry.path(), "the entry"))
        .collect();
    let again = next::again("check", &flags, &entries?);
    let them = if failed.len() == 1 { "it" } else { "them" };
    Err(format!("to check {them} again: {again}"))
}

/// A missing default configuration is fine. A missing file named with `--config` is an error.
fn check_config(config: Option<&str>) -> Result<Option<(PathBuf, config::ForCheck)>, String> {
    let path = match config {
        Some(config) => PathBuf::from(config),
        None => match config::default_path() {
            // If the lookup fails, try reading the file so the operator sees the error.
            Ok(path) if path.try_exists().unwrap_or(true) => path,
            Ok(_) | Err(_) => return Ok(None),
        },
    };
    let config = config::for_check(&path)?;
    Ok(Some((path, config)))
}

fn fmt(flags: cli::Fmt) -> Result<Exit, String> {
    let cli::Fmt { paths, check } = flags;
    let formatter = style::Formatter::beside()?;
    let mut files = Vec::new();
    if paths.is_empty() {
        style::star_files(Path::new("."), &mut files)?;
        // Said by their paths below the working directory, as `.` adds nothing to them.
        for file in &mut files {
            if let Ok(below) = file.strip_prefix(".") {
                *file = below.to_owned();
            }
        }
    }
    for path in &paths {
        style::star_files(Path::new(path), &mut files)?;
    }
    let mut failed = Vec::new();
    for file in files {
        let problem = match style::formatted(&formatter, &file, check) {
            Ok(false) if check => format!("{}: the file isn't formatted", file.display()),
            Ok(_) => continue,
            Err(problem) => problem,
        };
        say(problem);
        failed.push(file);
    }
    if failed.is_empty() {
        return Ok(Exit::Success);
    }
    let failed: Result<Vec<String>, String> = (failed.iter())
        .map(|file| match file.to_str() {
            Some(file) => workspace::absolute_utf8(file, "the file"),
            None => Err(format!(
                "{} isn't UTF-8, as the commands that `pumpkin` says to run next name it: give \
                 it a name that is",
                file.display()
            )),
        })
        .collect();
    let failed = failed?;
    let them = if failed.len() == 1 { "it" } else { "them" };
    let again = if check { "" } else { " again" };
    Err(format!(
        "to format {them}{again}: {}",
        next::again("fmt", &[], &failed)
    ))
}

fn arg_flags(args: &lang::Args) -> impl Iterator<Item = String> {
    let flags = args
        .iter()
        .map(|(name, value)| ["--arg".to_owned(), format!("{name}={value}")]);
    flags.flatten()
}

fn task_problems(entry: &star::Entry, problems: &lang::Problems) -> String {
    // Each problem reads as its first line names its place and those after show it, so only the
    // line that closes them is said as `pumpkin`'s.
    show(&Text::escaped(&format!("{problems}\n")));
    closing_problems(format_args!("{entry}: the task has"), problems.count())
}

fn default_runs() -> Result<String, String> {
    let runs = Workspace::find()?.runs();
    runs.into_os_string().into_string().map_err(|runs| {
        format!(
            "the workspace's runs directory {} isn't UTF-8, as the commands that `pumpkin` says \
             to run next name it: move the workspace to a UTF-8 path, or name a UTF-8 directory \
             with `--runs`",
            Path::new(&runs).display()
        )
    })
}

fn config_path(given: Option<String>) -> Result<PathBuf, String> {
    given.map_or_else(config::default_path, |config| Ok(PathBuf::from(config)))
}

fn closing_problems(has: fmt::Arguments<'_>, count: usize) -> String {
    let problems = counted(count, "problem");
    format!("{has} {problems}")
}

pub(crate) fn buildkit_builder(config: BuildKitConfig, reader: Reader) -> Result<BuildKit, String> {
    let workspace = Workspace::find()?;
    let mut buildkit = BuildKit::connect(config, &workspace.buildkit())?;
    if reader == Reader::Follower
        && let Some(scratch) = job::Volumes::discover(workspace.repository())?
            .staging_dir()
            .map(Path::to_owned)
    {
        buildkit = buildkit.with_staging_dir(scratch);
    }
    Ok(buildkit)
}
