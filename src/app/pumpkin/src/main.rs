use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{env, fmt};

use engine::{BuildKit, BuildKitConfig};
use runtime::Record;
use rustix::fs::Mode;
use rustix::process::umask;
use schema::words::counted;
use stdx::Context;
use stdx::terminal::Text;
use view::Remote as _;
use voice::{Exit, advise, next, print, say, show};
use workspace::Workspace;

mod cli;
mod driver;
mod guides;
mod keydir;
mod run;

use progress::ending::{Printed, end, follow, here};
use progress::listing::{listed_in, printed_listing, said_beside};
use reap::{ReapedRuns, STOPPING, Scope, signalled};
use run::{driver_run, start};

// musl's allocator is much slower than glibc's at reading a run's records, as ripgrep found of its
// own work, and mimalloc builds with a C compiler alone, where jemalloc needs `make`:
// <https://github.com/BurntSushi/ripgrep/blob/91f5d22ef48bde459d90a8c7dbeab416e97d0f2b/crates/core/main.rs#L19-L36>
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Exit {
    stdx::abort_on_panic();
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
        Ok(cli::Command::Job(flags)) => job(flags),
        Ok(cli::Command::Driver(driver)) => driver_run(driver),
        Ok(cli::Command::Install(target)) => controller_host::install(&target),
        Ok(cli::Command::CheckDeployment(settings)) => aws_host::deployment::check(&settings),
        Ok(cli::Command::Members) => controller_host::members(),
        Ok(cli::Command::Release) => controller_host::release(),
        Ok(cli::Command::Active { wait }) => controller_host::active(wait),
        Ok(cli::Command::CheckMembers(dir)) => keydir::check(&dir),
        Ok(cli::Command::Idle) => aws_host::idle(),
        Ok(cli::Command::Serve(member)) => controller_host::serve(&member),
        Ok(cli::Command::Guide(request)) => request.render().and_then(|text| printed(&text)),
        Ok(cli::Command::Print(text)) => printed(&text),
        Ok(cli::Command::Usage(usage)) => {
            show(&Text::escaped(&usage));
            return Exit::Usage;
        }
        Err(refusal) => return usage_error(refusal),
    };
    finish(done)
}

fn printed(text: &str) -> Result<Exit, String> {
    print(text.as_bytes()).context("printing to the standard output failed")?;
    Ok(Exit::Success)
}

fn usage_error(refusal: cli::Refusal) -> Exit {
    let cli::Refusal { message, help } = refusal;
    say(message);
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    Operator,
    Follower,
}

impl Reader {
    const ALL: [Self; 2] = [Self::Operator, Self::Follower];

    fn word(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Follower => "follower",
        }
    }
}

fn runs_dir(given: Option<String>) -> Result<(String, String), String> {
    if let Some(runs) = given {
        let absolute = workspace::absolute_utf8(&runs, "the runs directory")?;
        return Ok((runs, absolute));
    }
    let runs = Workspace::find()?.runs_utf8()?;
    Ok((runs.clone(), runs))
}

fn client_of<'r>(
    run: &'r cli::RunName,
    reach: &cli::Reach,
) -> Result<Option<(config::Client, &'r str)>, String> {
    let cli::Reach::Configured { config, controller } = reach else {
        return Ok(None);
    };
    match (run, config, controller) {
        (cli::RunName::Record(path), _, Some(name)) => Err(format!(
            "`{path}` is a record's path, and `--controller` names controller `{name}`, where a \
             run is named by its id: give the run's id, or leave out `--controller`"
        )),
        (cli::RunName::Record(path), Some(config), None) => Err(format!(
            "`{path}` is a record's path, and `--config` names configuration `{config}`, which \
             finds a run by its id: give the run's id, or leave out `--config`"
        )),
        (cli::RunName::Record(_), None, None) => Ok(None),
        (cli::RunName::Prefix(prefix), config, name) => {
            let client = client_of_runs(config.as_deref(), name.as_ref())?;
            Ok(client.map(|client| (client, prefix.as_str())))
        }
    }
}

fn reaching(reach: &cli::Reach) -> Result<Option<config::Client>, String> {
    match reach {
        cli::Reach::Runs(_) => Ok(None),
        cli::Reach::Configured { config, controller } => {
            client_of_runs(config.as_deref(), controller.as_ref())
        }
    }
}

fn client_of_runs(
    config: Option<&str>,
    controller: Option<&config::controller::Name>,
) -> Result<Option<config::Client>, String> {
    config::client(config, controller).map_err(|unreached| match unreached {
        config::Unreached::Broken(error) if config.is_none() && controller.is_none() => {
            say(error);
            "to act on this machine's runs instead, name their directory with `--runs`".to_owned()
        }
        unreached => unreached.into(),
    })
}

fn run(flags: cli::Run) -> Result<Exit, String> {
    let controller = match &flags.recording {
        cli::Recording::On(controller) => Some(controller),
        cli::Recording::Here(_) => None,
    };
    if let Some(client) = config::client(flags.config.as_deref(), controller)? {
        let cli::Run {
            entry,
            args: cli::TaskArgs(args),
            recording,
            config: _,
            wait: cli::Waiting(wait),
        } = flags;
        let runs = matches!(recording, cli::Recording::Here(Some(_)));
        unsendable(&client, &[("`--runs`", runs)])?;
        return controller::run(&client, &entry, &args, wait);
    }
    start(
        &runtime::new_id(SystemTime::now())?,
        flags,
        Reader::Operator,
    )
}

fn unsendable(client: &config::Client, flags: &[(&str, bool)]) -> Result<(), String> {
    let given: Vec<&str> = flags
        .iter()
        .filter(|(_, given)| *given)
        .map(|(flag, _)| *flag)
        .collect();
    if given.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} names this machine's, but its configuration sends runs to controller `{}`: leave it \
         out",
        given.join(" and "),
        client.controller.name
    ))
}

fn wait(flags: cli::Wait) -> Result<Exit, String> {
    let cli::Wait {
        run,
        reach,
        printed: cli::Outcome(printed),
    } = flags;
    if let Some((client, prefix)) = client_of(&run, &reach)? {
        let name = &client.controller.name;
        if let Ok(record) = Record::find(&controller::copies(name)?, prefix)
            && let Some(ending) = record.ending()?
        {
            let args = here(&record, client.config.as_deref(), Some(&name.to_string()))?;
            return end(&record, &ending, printed, &controller::at(&client), &args);
        }
        return controller::wait(&client, prefix, printed);
    }
    let (record, runs) = found(run, reach.runs())?;
    follow(&record, "wait", &next::At::Runs(runs), printed)
}

fn cancel(flags: cli::Cancel) -> Result<Exit, String> {
    let cli::Cancel {
        run,
        reach,
        any_member,
    } = flags;
    if let Some((client, prefix)) = client_of(&run, &reach)? {
        return controller::cancel(&client, prefix, any_member);
    }
    let (record, runs) = found(run, reach.runs())?;
    let named = &next::At::Runs(runs);
    if signalled(&record)? {
        say(format_args!(
            "stopping run {}, recorded in {}: {STOPPING}",
            record.id(),
            record.dir().display()
        ));
    }
    let reached = Scope::Local.ended(&record)??.said(named)?;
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

fn reap(reach: cli::Reach) -> Result<Exit, String> {
    if let Some(client) = reaching(&reach)? {
        return controller::reap(&client);
    }
    let runs = reach.runs();
    let given = runs.is_some();
    let (runs, absolute) = runs_dir(runs)?;
    let runs = Path::new(&runs);
    let named = &next::At::Runs(absolute);
    let mut swept = ReapedRuns::default();
    if given || runs.try_exists().context(runs.display())? {
        Scope::Local.sweep(runs, |reaping| swept.said(reaping, named))?;
    }
    Ok(swept.report(named))
}

fn ls(flags: cli::Ls) -> Result<Exit, String> {
    let cli::Ls {
        reach,
        all,
        json,
        prefixes,
    } = flags;
    if let Some(client) = reaching(&reach)? {
        return controller::ls(&client, &prefixes, all, json);
    }
    let runs = reach.runs();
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

fn job(flags: cli::Job) -> Result<Exit, String> {
    let cli::Job { id, tree, run } = flags;
    let controller_host::Prepared { config, controller } = controller_host::prepare(&id, &tree)?;
    let run = cli::Run {
        recording: cli::Recording::On(controller),
        config: Some(config),
        wait: cli::Waiting(None),
        ..run
    };
    let exit = start(&id, run, Reader::Follower)?;
    if exit == Exit::Success {
        let runs = Workspace::find()?.runs_utf8()?;
        let record = Record::open(&Path::new(&runs).join(id.as_str()))?;
        drop(record.wait(|| {})?);
    }
    Ok(exit)
}

fn view(flags: cli::View) -> Result<Exit, String> {
    let cli::View { reach, port } = flags;
    let (runs, serving) = if let Some(client) = reaching(&reach)? {
        let viewing = controller::Viewing::reach(&client)?;
        let serving = format!("controller `{}`'s runs", viewing.name());
        (view::Runs::controller(Box::new(viewing)), serving)
    } else {
        let runs = reach.runs();
        let given = runs.is_some();
        let (runs, absolute) = runs_dir(runs)?;
        let serving = format!("the runs in {runs}");
        (view::Runs::here(runs, given, absolute), serving)
    };
    match view::view(runs, &serving, port)? {}
}

fn found(run: cli::RunName, runs: Option<String>) -> Result<(Record, String), String> {
    let path = match run {
        cli::RunName::Record(path) => path,
        cli::RunName::Prefix(prefix) => {
            let (dir, absolute) = runs_dir(runs)?;
            return Ok((Record::find(Path::new(&dir), &prefix)?, absolute));
        }
    };
    let record = Record::open(Path::new(&path))?;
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
    let formatter = task::Formatter::embedded().map_err(|error| {
        format!("`check` lints a task's files with the formatter that `pumpkin` embeds: {error}")
    })?;
    let settings = check_config(config.as_deref())?;
    let mut failed = Vec::new();
    for entry in &entries {
        match task::check(entry, &args, &formatter) {
            Ok(Ok(task::Checked {
                lint,
                workflow,
                source_map,
            })) => {
                let mut passed = true;
                if let Err(problems) = lint {
                    say(task::problems(entry, &problems));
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
            Ok(Err(problems)) => say(task::problems(entry, &problems)),
            Err(error) => say(format_args!("{entry}: {error}")),
        }
        failed.push(entry);
    }
    if failed.is_empty() {
        return Ok(Exit::Success);
    }
    let mut flags = task::arg_flags(&args).collect::<Vec<String>>();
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

fn check_config(config: Option<&str>) -> Result<Option<(PathBuf, config::ForCheck)>, String> {
    let path = match config {
        Some(config) => PathBuf::from(config),
        None => match config::default_path() {
            Ok(path) if path.try_exists().unwrap_or(true) => path,
            Ok(_) | Err(_) => return Ok(None),
        },
    };
    let config = config::for_check(&path)?;
    Ok(Some((path, config)))
}

fn fmt(flags: cli::Fmt) -> Result<Exit, String> {
    let cli::Fmt { paths, check } = flags;
    let formatter = task::Formatter::embedded().map_err(|error| {
        format!("`fmt` formats with the formatter that `pumpkin` embeds: {error}")
    })?;
    let mut files = Vec::new();
    if paths.is_empty() {
        task::star_files(Path::new("."), &mut files)?;
        for file in &mut files {
            if let Ok(below) = file.strip_prefix(".") {
                *file = below.to_owned();
            }
        }
    }
    for path in &paths {
        task::star_files(Path::new(path), &mut files)?;
    }
    let mut failed = Vec::new();
    for file in files {
        let problem = match task::formatted(&formatter, &file, check) {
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

fn config_path(given: Option<String>) -> Result<PathBuf, String> {
    given.map_or_else(config::default_path, |config| Ok(PathBuf::from(config)))
}

fn closing_problems(has: fmt::Arguments<'_>, count: usize) -> String {
    let problems = counted(count, "problem");
    format!("{has} {problems}")
}

fn buildkit_builder(config: BuildKitConfig, reader: Reader) -> Result<BuildKit, String> {
    let workspace = Workspace::find()?;
    let mut buildkit = BuildKit::connect(config, &workspace.buildkit())?;
    if reader == Reader::Follower
        && let Some(scratch) = controller_host::staging_dir(workspace.repository())?
    {
        buildkit = buildkit.with_staging_dir(scratch);
    }
    Ok(buildkit)
}
