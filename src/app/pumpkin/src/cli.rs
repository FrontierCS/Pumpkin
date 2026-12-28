#[macro_use]
mod help;
pub mod admin;
mod flags;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use config::controller::Name as Controller;
use members::Member;
use progress::ending::Printed;
use provider::RunTag;
use schema::ir::Sha256Digest;
use task::Entry;
use workspace::guides::Collection;

use self::flags::PROGRAM as PUMPKIN;
use self::help::{Page, Program};
use crate::guides;

/// What a `pumpkin` or `pumpkin-admin` command line asks for.
pub enum Command {
    Run(Run),
    Wait(Wait),
    Ls(Ls),
    Show(Show),
    Cancel(Cancel),
    Reap(Reach),
    Check(Check),
    Fmt(Fmt),
    View(View),
    Job(Job),
    Driver(Driver),
    Install(controller_host::Target),
    CheckDeployment(aws::ParameterArn),
    Idle,
    Members,
    Release,
    Active { wait: bool },
    CheckMembers(PathBuf),
    Serve(Member),
    Guide(guides::Request),
    Print(String),
    Usage(String),
}

fn to_print(outcome: bool) -> Printed {
    if outcome {
        Printed::Outcome
    } else {
        Printed::Nothing
    }
}

/// Where a command looks for runs: the directory that `--runs` names, or what the configuration
/// and `--controller` say.
pub enum Reach {
    Runs(String),
    Configured {
        config: Option<String>,
        controller: Option<Controller>,
    },
}

impl Reach {
    pub fn runs(&self) -> Option<&str> {
        match self {
            Self::Runs(runs) => Some(runs),
            Self::Configured { .. } => None,
        }
    }
}

const RECORDED: &str = ", as a run's record keeps each path that `run` is given: name one that is";

const NAMED_NEXT: &str = ", as the commands that `pumpkin` says to run next name it: name one \
                          that is";

const RUNS_NAMED_NEXT: &str = ", as the commands that `pumpkin` says to run next name it: name \
                               a directory with a UTF-8 path";

fn utf8(name: &str, value: OsString, why: &str) -> Result<String, String> {
    (value.into_string()).map_err(|_| format!("{name}: it isn't UTF-8{why}"))
}

fn invalid<T>(name: &str, parsed: Result<T, String>) -> Result<T, String> {
    parsed.map_err(|problem| format!("{name}: {problem}"))
}

fn path_of(name: &str, value: OsString) -> Result<String, String> {
    utf8(name, value, NAMED_NEXT)
}

fn one_of<T: Copy>(
    name: &str,
    all: &[T],
    word: fn(T) -> &'static str,
    given: Option<String>,
) -> Result<T, String> {
    let words: Vec<String> = all
        .iter()
        .map(|value| format!("`{}`", word(*value)))
        .collect();
    let words = words.join(", ");
    let Some(given) = given else {
        return Err(format!("{name}: name one of {words}"));
    };
    let found = all.iter().copied().find(|value| word(*value) == given);
    found.ok_or_else(|| format!("{name}: `{given}` isn't one of {words}: name one"))
}

fn needed<T>(name: &str, value: Option<T>, hint: &str) -> Result<T, String> {
    value.ok_or_else(|| format!("{name}: {hint}"))
}

const ENTRY: &str = "name a task's entry file";

fn entry_of(value: OsString) -> Result<Entry, String> {
    invalid("<entry>", Entry::parse(path_of("<entry>", value)?))
}

fn controller_of(value: OsString) -> Result<Controller, String> {
    let why = ", as every controller's name is: name one";
    let name = utf8("--controller", value, why)?;
    invalid("--controller", Controller::try_from(name))
}

fn task_args(given: Vec<OsString>) -> Result<lang::Args, String> {
    let why = ", as every arg's name and value is: give it in UTF-8";
    let given: Result<Vec<String>, String> = (given.into_iter())
        .map(|arg| utf8("--arg", arg, why))
        .collect();
    lang::Args::parse(given?.iter().map(String::as_str)).map_err(|problems| {
        let Some(first) = problems.into_iter().next() else {
            unreachable!("`lang::Args::parse` failed with no problem, though it fails with each")
        };
        first
    })
}

fn reach(
    runs: Option<OsString>,
    config: Option<OsString>,
    controller: Option<OsString>,
) -> Result<Reach, String> {
    let runs = runs
        .map(|runs| utf8("--runs", runs, RUNS_NAMED_NEXT))
        .transpose()?;
    let config = config
        .map(|config| path_of("--config", config))
        .transpose()?;
    let controller = controller.map(controller_of).transpose()?;
    match (runs, config, controller) {
        (Some(runs), None, None) => Ok(Reach::Runs(runs)),
        (None, config, controller) => Ok(Reach::Configured { config, controller }),
        (Some(_), _, _) => Err(
            "--runs can't be used with --config or --controller: they reach a \
                                controller's runs, and --runs a directory of this machine's"
                .to_owned(),
        ),
    }
}

/// Its paths are UTF-8, so that a run's record keeps them, and a command that names them names the
/// same files.
pub struct Run {
    pub entry: Entry,
    pub args: lang::Args,
    pub recording: Recording,
    pub config: Option<String>,
    /// What `run` prints once it has followed the run to its end, if it follows it.
    pub wait: Option<Printed>,
}

/// Where a run is recorded: in a directory of this machine's, which `--runs` may name, or by the
/// controller that `--controller` names. `run` sends the latter to that controller, so only a job
/// drives one.
pub enum Recording {
    Here(Option<String>),
    On(Controller),
}

impl Recording {
    pub fn runs(&self) -> Option<&str> {
        match self {
            Self::Here(runs) => runs.as_deref(),
            Self::On(_) => None,
        }
    }
}

fn run_of(flags: flags::Run) -> Result<Run, String> {
    let flags::Run {
        entry,
        arg,
        runs,
        config,
        controller,
        wait,
        outcome,
    } = flags;
    let runs = runs
        .map(|runs| utf8("--runs", runs, RECORDED))
        .transpose()?;
    let config = (config.map(|config| utf8("--config", config, RECORDED))).transpose()?;
    let controller = controller.map(controller_of).transpose()?;
    let recording = match (runs, controller) {
        (runs, None) => Recording::Here(runs),
        (None, Some(controller)) => Recording::On(controller),
        (Some(_), Some(_)) => {
            return Err(
                "--runs can't be used with --controller: the controller records the run, not \
                 a directory of this machine's"
                    .to_owned(),
            );
        }
    };
    let wait = match (wait, outcome) {
        (false, true) => return Err("--outcome needs --wait: give both, or neither".to_owned()),
        (wait, outcome) => wait.then_some(to_print(outcome)),
    };
    Ok(Run {
        entry: entry_of(needed("<entry>", entry, ENTRY)?)?,
        args: task_args(arg)?,
        recording,
        config,
        wait,
    })
}

/// Its paths are UTF-8, as those of `ls`, `cancel` and `reap` are, so that a command that names
/// them names the same files.
pub struct Wait {
    pub run: RunName,
    pub reach: Reach,
    pub printed: Printed,
}

pub struct View {
    pub reach: Reach,
    pub port: Option<u16>,
}

pub struct Ls {
    pub reach: Reach,
    pub all: bool,
    pub json: bool,
    pub prefixes: Vec<String>,
}

fn ls_of(flags: flags::Ls) -> Result<Ls, String> {
    let flags::Ls {
        prefix,
        runs,
        config,
        controller,
        all,
        json,
    } = flags;
    if all && !prefix.is_empty() {
        return Err(
            "--all can't be used with a prefix: it lists every run, not those that a \
                    prefix matches"
                .to_owned(),
        );
    }
    let why = ", as every id is: name a prefix of an id";
    let prefixes: Result<Vec<String>, String> = (prefix.into_iter())
        .map(|prefix| utf8("<prefix>", prefix, why))
        .collect();
    Ok(Ls {
        reach: reach(runs, config, controller)?,
        all,
        json,
        prefixes: prefixes?,
    })
}

pub struct Show {
    pub run: RunName,
    pub reach: Reach,
    pub json: bool,
}

pub struct Cancel {
    pub run: RunName,
    pub reach: Reach,
    pub any_member: bool,
}

pub struct Check {
    pub entries: Vec<Entry>,
    pub args: lang::Args,
    pub config: Option<String>,
}

fn check_of(flags: flags::Check) -> Result<Check, String> {
    let flags::Check { entry, arg, config } = flags;
    let entry = needed("<entry>", (!entry.is_empty()).then_some(entry), ENTRY)?;
    let entries: Result<Vec<Entry>, String> = entry.into_iter().map(entry_of).collect();
    Ok(Check {
        entries: entries?,
        args: task_args(arg)?,
        config: config
            .map(|config| path_of("--config", config))
            .transpose()?,
    })
}

pub struct Fmt {
    pub paths: Vec<String>,
    pub check: bool,
}

pub struct Job {
    pub id: RunTag,
    pub tree: Sha256Digest,
    pub run: Run,
}

pub struct Driver {
    pub run_pid: u32,
    pub id: RunTag,
    pub run: Vec<OsString>,
}

/// A run named by its record's path, which has a `/`, or by its id or a prefix of it.
pub enum RunName {
    Record(String),
    Prefix(String),
}

fn run_name(run: Option<OsString>) -> Result<RunName, String> {
    let hint = "name a run by its id, a prefix of it, or its record's path";
    let run = needed("<run>", run, hint)?;
    if run.as_bytes().contains(&b'/') {
        let why = ", as the commands that `pumpkin` says to run next name it: name a record with \
                  a UTF-8 path";
        return utf8("<run>", run, why).map(RunName::Record);
    }
    let why = ", as every id is: name an id, a prefix of one, or a record's path, which has a `/`";
    utf8("<run>", run, why).map(RunName::Prefix)
}

fn run_tag(id: String) -> Result<RunTag, String> {
    invalid("<id>", RunTag::try_from(id))
}

/// A command line that is refused.
pub struct Refusal {
    pub message: String,
    /// The command line that prints the help of the command that was refused.
    pub help: String,
}

/// The first word of a command line that isn't a flag, the command it names, and the command's
/// action that the next word names.
struct Asked {
    first: Option<usize>,
    command: Option<&'static Page>,
    action: Option<&'static Page>,
}

impl Asked {
    fn of(program: &Program, args: &[OsString]) -> Self {
        let first = args
            .iter()
            .position(|arg| !arg.as_bytes().starts_with(b"-"));
        let command = first.and_then(|at| program.top.action(&args[at]));
        let next = first.and_then(|at| args.get(at + 1));
        let action = command
            .zip(next)
            .filter(|(_, next)| !next.as_bytes().starts_with(b"-"))
            .and_then(|(command, next)| command.action(next));
        Self {
            first,
            command,
            action,
        }
    }
}

/// Reads `args`, which leave out the program's name, into the command that they ask for.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, Refusal> {
    read(&PUMPKIN, args, |args| {
        let parsed = flags::Pumpkin::from_vec(args).map_err(|error| error.to_string())?;
        command_of(parsed.subcommand)
    })
}

/// Reads `args`, a command line of `program` without its name.
fn read(
    program: &Program,
    args: impl IntoIterator<Item = OsString>,
    command: impl FnOnce(Vec<OsString>) -> Result<Command, String>,
) -> Result<Command, Refusal> {
    let args: Vec<OsString> = args.into_iter().collect();
    let asked = Asked::of(program, &args);
    if let Some(print) = printed(program, &args, &asked) {
        return Ok(print);
    }
    let name = program.top.name;
    let help = match (asked.command, asked.action) {
        (Some(command), Some(action)) => {
            format!("{name} {} {} --help", command.name, action.name)
        }
        (Some(command), None) => format!("{name} help {}", command.name),
        (None, _) => format!("{name} help"),
    };
    named(program, &args, &asked)
        .and_then(|()| command(args))
        .map_err(|message| Refusal { message, help })
}

/// Refuses a first word that names no command of `program`, which no flag came before.
fn named(program: &Program, args: &[OsString], asked: &Asked) -> Result<(), String> {
    let Some(word) = asked.first.filter(|at| *at == 0).map(|at| &args[at]) else {
        return Ok(());
    };
    if asked.command.is_some() || program.hidden.iter().any(|hidden| word == hidden) {
        return Ok(());
    }
    Err(format!(
        "`{}` is no command: name one of {}",
        word.to_string_lossy(),
        program.names()
    ))
}

/// What `args`, a command line of `program` without its name, ask it to print: its usage, if
/// `args` are empty or name only a command that has actions, the help of the command that `asked`
/// names, for `-h` or `--help` before `--`, or the version, for `-V` or `--version` before the
/// command.
fn printed(program: &Program, args: &[OsString], asked: &Asked) -> Option<Command> {
    if args.is_empty() {
        return Some(Command::Usage(program.render(&[])));
    }
    if args.len() == 1
        && let Some(page) = asked.command
        && !page.actions.is_empty()
    {
        return Some(Command::Usage(program.render(&[page])));
    }
    let mut options = args.iter().take_while(|arg| *arg != "--");
    if options.any(|arg| arg == "-h" || arg == "--help") {
        return Some(match (asked.command, asked.action) {
            (Some(command), Some(action)) => Command::Print(program.render(&[command, action])),
            (Some(command), None) => Command::Print(program.render(&[command])),
            (None, _) => top_help(program),
        });
    }
    let before = &args[..asked.first.unwrap_or(args.len())];
    if before.iter().any(|arg| arg == "-V" || arg == "--version") {
        return Some(Command::Print(format!(
            "{} {}\n",
            program.top.name,
            runtime::BUILD
        )));
    }
    None
}

fn top_help(program: &Program) -> Command {
    let text = program.render(&[]);
    match workspace::shipped_docs() {
        Ok(Some(docs)) => Command::Print(format!(
            "{text}\nThe docs are in this directory:\n  {}\n",
            docs.display()
        )),
        _ => Command::Print(text),
    }
}

fn command_of(command: flags::PumpkinCmd) -> Result<Command, String> {
    use flags::PumpkinCmd as Cmd;
    Ok(match command {
        Cmd::Run(run) => Command::Run(run_of(run)?),
        Cmd::Wait(wait) => Command::Wait(Wait {
            run: run_name(wait.run)?,
            reach: reach(wait.runs, wait.config, wait.controller)?,
            printed: to_print(wait.outcome),
        }),
        Cmd::Ls(ls) => Command::Ls(ls_of(ls)?),
        Cmd::Show(show) => Command::Show(Show {
            run: run_name(show.run)?,
            reach: reach(show.runs, show.config, show.controller)?,
            json: show.json,
        }),
        Cmd::Cancel(cancel) => Command::Cancel(Cancel {
            run: run_name(cancel.run)?,
            reach: reach(cancel.runs, cancel.config, cancel.controller)?,
            any_member: cancel.any_member,
        }),
        Cmd::Reap(reap) => Command::Reap(reach(reap.runs, reap.config, reap.controller)?),
        Cmd::Check(check) => Command::Check(check_of(check)?),
        Cmd::Fmt(fmt) => {
            let paths: Result<Vec<String>, String> = (fmt.path.into_iter())
                .map(|path| path_of("<path>", path))
                .collect();
            Command::Fmt(Fmt {
                paths: paths?,
                check: fmt.check,
            })
        }
        Cmd::View(view) => Command::View(View {
            reach: reach(view.runs, view.config, view.controller)?,
            port: view.port,
        }),
        Cmd::Controller(controller) => controller_command(controller.subcommand)?,
        Cmd::Driver(driver) => Command::Driver(Driver {
            run_pid: driver.run_pid,
            id: run_tag(driver.id)?,
            run: driver.command,
        }),
        Cmd::Docs(flags) => Command::Guide(guides::Request {
            collection: Collection::Docs,
            name: flags.topic,
            path: flags.path,
        }),
        Cmd::Examples(flags) => Command::Guide(guides::Request {
            collection: Collection::Examples,
            name: flags.name,
            path: flags.path,
        }),
        Cmd::Help(topic) => help_of(&PUMPKIN, topic.command)?,
    })
}

fn controller_command(action: flags::ControllerCmd) -> Result<Command, String> {
    use flags::ControllerCmd as Action;
    Ok(match action {
        Action::Job(job) => {
            let tree = Sha256Digest::from_hex(&job.tree).ok_or(
                "--tree: it isn't 64 lowercase hexadecimal digits: give the SHA-256 of the \
                 tree's manifest",
            )?;
            Command::Job(Job {
                id: run_tag(needed("<id>", job.id, "name the job's id")?)?,
                tree,
                run: job_run(job.command)?,
            })
        }
        Action::Serve(serve) => {
            Command::Serve(invalid("--member", Member::try_from(serve.member))?)
        }
    })
}

fn job_run(command: Vec<OsString>) -> Result<Run, String> {
    match parse(command) {
        Ok(Command::Run(run)) => Ok(run),
        Ok(_) => Err("the job's command isn't `run`: give one".to_owned()),
        Err(refusal) => Err(refusal.message),
    }
}

fn help_of(program: &Program, name: Option<String>) -> Result<Command, String> {
    let Some(name) = name else {
        return Ok(top_help(program));
    };
    if let Some(page) = program.top.action(OsStr::new(&name)) {
        return Ok(Command::Print(program.render(&[page])));
    }
    let page = (program.config_docs.filter(|_| name == "config")).unwrap_or(program.top.docs);
    Err(format!(
        "there is no help for `{name}`: name a command ({}), or read the docs at {}",
        program.names(),
        workspace::docs(page)
    ))
}
