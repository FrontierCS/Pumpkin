pub(crate) mod admin;

use std::ffi::OsString;
use std::iter;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::Duration;

use clap::builder::styling::{AnsiColor, Effects, Style, Styles};
use clap::builder::{OsStringValueParser, StyledStr, TypedValueParser};
use clap::error::ErrorKind;
use clap::{
    Arg, ArgAction, ArgMatches, Args, CommandFactory as _, FromArgMatches, Parser, Subcommand,
};
use config::controller::Name as Controller;
use members::Member;
use progress::ending::Printed;
use provider::RunTag;
use schema::ir::Sha256Digest;
use task::Entry;

use crate::Reader;

/// Run workflows of agents in sandboxes.
#[derive(Parser)]
#[command(
    name = "pumpkin",
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true,
    subcommand_value_name = "command",
    subcommand_help_heading = "Commands"
)]
enum Parsed {
    /// Check tasks without building or running them.
    #[command(after_help = docs("running.md#checking-a-task"))]
    Check(Check),
    /// Format `.star` files, going on past one that fails.
    #[command(after_help = docs("language.md#formatting-and-the-lint"))]
    Fmt(Fmt),
    /// Build a task and start a run of it.
    #[command(after_help = docs("running.md#running"))]
    Run(Run),
    /// Wait for a run's end: its milestones on stderr, then its summary and how to rerun it.
    #[command(after_help = docs("running.md#following-and-listing-runs"))]
    Wait(Wait),
    /// List runs and their states.
    #[command(after_help = docs("running.md#following-and-listing-runs"))]
    Ls(Ls),
    /// Stop a run and remove what it left; ending `cancel` doesn't end the stop.
    #[command(after_help = docs("running.md#stopping-runs-and-cleaning-up"))]
    Cancel(Cancel),
    /// Serve the runs to this machine's browser until a signal stops it.
    #[command(after_help = docs("record.md#the-page"))]
    View(View),
    /// Print the help of a command.
    #[command(after_help = docs("running.md"))]
    Help {
        /// The command whose help to print.
        #[arg(value_name = "command")]
        command: Option<String>,
    },
    /// Remove what ended runs left, printing the ids of the runs it cleaned.
    #[command(hide = true, after_help = docs("running.md#stopping-runs-and-cleaning-up"))]
    Reap(Reap),
    /// Run the controller's own commands.
    #[command(hide = true, after_help = docs(CONTROLLER_PAGE))]
    #[command(disable_help_subcommand = true, subcommand_value_name = "action")]
    #[command(subcommand_help_heading = "Actions")]
    Controller {
        #[command(subcommand)]
        action: Action,
    },
    /// Drive a run that `pumpkin run` starts.
    #[command(hide = true)]
    Driver(Driver),
}

const RARE: [&str; 2] = ["reap", "controller"];

/// The actions of `pumpkin controller`.
#[derive(Subcommand)]
enum Action {
    /// Run a client's `run` as a job.
    #[command(after_help = docs(CONTROLLER_PAGE))]
    Job {
        /// The job's id, which its run takes.
        #[arg(value_name = "id", value_parser = run_tag)]
        id: RunTag,
        /// The SHA-256 of the manifest of the job's tree in the controller's store.
        #[arg(long, value_name = "sha256")]
        #[arg(value_parser = tree)]
        tree: Sha256Digest,
        /// `run` with its arguments, but not `--config`, which the job writes.
        #[arg(last = true, required = true, value_name = "command")]
        command: Vec<OsString>,
    },
    #[command(hide = true)]
    Boot,
    /// Answer a client on the standard input and output.
    #[command(after_help = docs(CONTROLLER_PAGE))]
    Serve {
        /// The member that the controller's forced command names for the link.
        #[arg(long, value_name = "member")]
        #[arg(value_parser = |member: &str| Member::try_from(member.to_owned()))]
        member: Member,
    },
}

/// What a `pumpkin` or `pumpkin-admin` command line asks for.
pub(crate) enum Command {
    Run(Run),
    Wait(Wait),
    Ls(Ls),
    Cancel(Cancel),
    Reap(Reap),
    Check(Check),
    Fmt(Fmt),
    View(View),
    Job(Job),
    Driver(Driver),
    Install(controller_host::host::Target),
    CheckDeployment(aws::ParameterArn),
    Idle,
    Members,
    Release,
    Active { wait: bool },
    CheckMembers(PathBuf),
    Serve(Member),
    Help(Help),
    Print(StyledStr),
}

impl Command {
    /// The `run` that this command line asks for, if it asks for one.
    pub(crate) fn into_run(self) -> Option<Run> {
        match self {
            Self::Run(run) => Some(run),
            Self::Wait(_)
            | Self::Ls(_)
            | Self::Cancel(_)
            | Self::Reap(_)
            | Self::Check(_)
            | Self::Fmt(_)
            | Self::View(_)
            | Self::Job(_)
            | Self::Driver(_)
            | Self::Install(_)
            | Self::CheckDeployment(_)
            | Self::Idle
            | Self::Members
            | Self::Release
            | Self::Active { .. }
            | Self::CheckMembers(_)
            | Self::Serve(_)
            | Self::Help(_)
            | Self::Print(_) => None,
        }
    }
}

/// The help of `program`, of a command that `name` names, or of the controller's `action`.
pub(crate) struct Help {
    program: Program,
    name: Option<String>,
    action: Option<String>,
}

impl Help {
    pub(crate) fn render(&self) -> StyledStr {
        let Self {
            program,
            name,
            action,
        } = self;
        let mut text = help(&mut program.command(), name.as_deref(), action.as_deref());
        if let (Program::Pumpkin, None) = (program, name)
            && let Some(docs) = workspace::shipped_docs()
        {
            text.push_str(&format!(
                "\nThis release's docs are in this directory:\n  {}\n",
                docs.display()
            ));
        }
        text
    }
}

/// The program that a command line is for. One executable runs as either, by its name.
#[derive(Clone, Copy)]
enum Program {
    Pumpkin,
    Admin,
}

impl Program {
    fn name(self) -> &'static str {
        match self {
            Self::Pumpkin => "pumpkin",
            Self::Admin => admin::NAME,
        }
    }

    fn command(self) -> clap::Command {
        match self {
            Self::Pumpkin => command(),
            Self::Admin => admin::command(),
        }
    }
}

const ARG: &str = "arg";

/// The `--arg` flag of the commands that evaluate a task, each value read as
/// [`lang::Args::parse`] reads it.
pub(crate) struct TaskArgs(pub(crate) lang::Args);

impl Args for TaskArgs {
    fn augment_args(command: clap::Command) -> clap::Command {
        let arg = Arg::new(ARG).long(ARG).value_name("name>=<value");
        let arg = arg.action(ArgAction::Append);
        let arg = arg.help("Set the arg that an `arg()` call declares as <name>");
        let utf8 = utf8(", as every arg's name and value is: give it in UTF-8");
        command.arg(arg.value_parser(utf8))
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for TaskArgs {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let given = matches.get_many::<String>(ARG).into_iter().flatten();
        let args = lang::Args::parse(given.map(String::as_str)).map_err(|problems| {
            let Some(first) = problems.into_iter().next() else {
                unreachable!(
                    "`lang::Args::parse` failed with no problem, though it fails with each"
                )
            };
            clap::Error::raw(ErrorKind::ValueValidation, first)
        })?;
        Ok(Self(args))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

const OUTCOME: &str = "outcome";

/// The `--outcome` flag: what a command that says how a run ended prints.
pub(crate) struct Outcome(pub(crate) Printed);

impl Args for Outcome {
    fn augment_args(command: clap::Command) -> clap::Command {
        let outcome = Arg::new(OUTCOME).long(OUTCOME).action(ArgAction::SetTrue);
        let help = "Print the run's outcome.json on standard output once it ends, even if it never \
                    started";
        command.arg(outcome.help(help))
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Outcome {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Ok(Self(if matches.get_flag(OUTCOME) {
            Printed::Outcome
        } else {
            Printed::Nothing
        }))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

const WAIT: &str = "wait";

/// Whether `run` follows the run to its end (`Some`), and what it then prints.
pub(crate) struct Waiting(pub(crate) Option<Printed>);

impl Args for Waiting {
    fn augment_args(command: clap::Command) -> clap::Command {
        let wait = Arg::new(WAIT).long(WAIT).action(ArgAction::SetTrue);
        let wait = wait.help("Follow the run to its end and exit as `pumpkin wait` does");
        let command = Outcome::augment_args(command.arg(wait));
        command.mut_arg(OUTCOME, |outcome| outcome.requires(WAIT))
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Waiting {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let Outcome(printed) = Outcome::from_arg_matches(matches)?;
        Ok(Self(matches.get_flag(WAIT).then_some(printed)))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Parses a UTF-8 value, and refuses another with `it isn't UTF-8` followed by `why`, which
/// starts with the punctuation that joins the two.
fn utf8(why: &'static str) -> impl TypedValueParser<Value = String> {
    OsStringValueParser::new().try_map(move |value| {
        value
            .into_string()
            .map_err(|_| format!("it isn't UTF-8{why}"))
    })
}

const RECORDED: &str = ", as a run's record keeps each path that `run` is given: name one that is";

const NAMED_NEXT: &str = ", as the commands that `pumpkin` says to run next name it: name one \
                          that is";

const RUNS_NAMED_NEXT: &str = ", as the commands that `pumpkin` says to run next name it: name \
                               a directory with a UTF-8 path";

fn entry() -> impl TypedValueParser<Value = Entry> {
    utf8(NAMED_NEXT).try_map(Entry::parse)
}

/// Its paths are UTF-8, so that a run's record keeps them, and a command that names them names the
/// same files.
#[derive(Args)]
pub(crate) struct Run {
    #[arg(value_name = "entry", value_parser = entry(), help = ENTRY_HELP)]
    pub(crate) entry: Entry,
    #[command(flatten)]
    pub(crate) args: TaskArgs,
    /// Where to record the run, refused whenever a controller is configured (default: `runs` in
    /// `$PUMPKIN_WORKSPACE`, or in the .pumpkin directory above this executable).
    #[arg(long, value_name = "dir", value_parser = utf8(RECORDED))]
    pub(crate) runs: Option<String>,
    #[arg(long, value_name = "file", value_parser = utf8(RECORDED), help = CONFIG_HELP)]
    pub(crate) config: Option<String>,
    #[arg(long, value_name = "name", value_parser = controller(), help = CONTROLLER_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) controller: Option<Controller>,
    #[command(flatten)]
    pub(crate) wait: Waiting,
}

impl Run {
    /// The path flags that were given, each as `(flag, value)`, in the order of the usage.
    pub(crate) fn given(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let Self {
            entry: _,
            args: _,
            runs,
            config,
            controller: _,
            wait: _,
        } = self;
        let flags = [("--runs", runs), ("--config", config)];
        (flags.into_iter()).filter_map(|(flag, value)| Some((flag, value.as_deref()?)))
    }
}

const RUN_HELP: &str = "A unique prefix of its id or random digits, or a record's path with a `/`";

const RUNS_HELP: &str = "Where runs are (default: where `run` records them)";

/// Its paths are UTF-8, as those of `ls`, `cancel` and `reap` are, so that a command that names
/// them names the same files.
#[derive(Args)]
pub(crate) struct Wait {
    #[arg(value_name = "run", value_parser = run_name(), help = RUN_HELP)]
    pub(crate) run: RunName,
    #[arg(long, value_name = "dir", value_parser = utf8(RUNS_NAMED_NEXT), help = RUNS_HELP)]
    pub(crate) runs: Option<String>,
    #[arg(long, value_name = "file", value_parser = utf8(NAMED_NEXT), help = CONFIG_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) config: Option<String>,
    #[arg(long, value_name = "name", value_parser = controller(), help = CONTROLLER_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) controller: Option<Controller>,
    #[command(flatten)]
    pub(crate) printed: Outcome,
}

#[derive(Args)]
pub(crate) struct View {
    #[arg(long, value_name = "dir", value_parser = utf8(RUNS_NAMED_NEXT), help = RUNS_HELP)]
    pub(crate) runs: Option<String>,
    #[arg(long, value_name = "file", value_parser = utf8(NAMED_NEXT), help = CONFIG_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) config: Option<String>,
    #[arg(long, value_name = "name", value_parser = controller(), help = CONTROLLER_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) controller: Option<Controller>,
    /// The port on 127.0.0.1 to serve at (default: a free one).
    #[arg(long, value_name = "port")]
    pub(crate) port: Option<u16>,
}

#[derive(Args)]
pub(crate) struct Ls {
    #[arg(long, value_name = "dir", value_parser = utf8(RUNS_NAMED_NEXT), help = RUNS_HELP)]
    pub(crate) runs: Option<String>,
    #[arg(long, value_name = "file", value_parser = utf8(NAMED_NEXT), help = CONFIG_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) config: Option<String>,
    #[arg(long, value_name = "name", value_parser = controller(), help = CONTROLLER_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) controller: Option<Controller>,
    #[arg(long, conflicts_with = "prefixes", help = all_help())]
    pub(crate) all: bool,
    #[arg(long, help = json_help())]
    pub(crate) json: bool,
    /// A prefix of runs' ids, listing every run it matches; an id is its UTC time and random
    /// digits, as 20261110-142233-9f3a2c1d.
    #[arg(value_name = "prefix", value_parser = utf8(", as every id is: name a prefix of an id"))]
    pub(crate) prefixes: Vec<String>,
}

#[derive(Args)]
pub(crate) struct Cancel {
    #[arg(value_name = "run", value_parser = run_name(), help = RUN_HELP)]
    pub(crate) run: RunName,
    #[arg(long, value_name = "dir", value_parser = utf8(RUNS_NAMED_NEXT), help = RUNS_HELP)]
    pub(crate) runs: Option<String>,
    #[arg(long, value_name = "file", value_parser = utf8(NAMED_NEXT), help = CONFIG_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) config: Option<String>,
    #[arg(long, value_name = "name", value_parser = controller(), help = CONTROLLER_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) controller: Option<Controller>,
    /// Match any member's runs on the controller, not only yours.
    #[arg(long)]
    pub(crate) any_member: bool,
}

#[derive(Args)]
pub(crate) struct Reap {
    #[arg(long, value_name = "dir", value_parser = utf8(RUNS_NAMED_NEXT), help = RUNS_HELP)]
    pub(crate) runs: Option<String>,
    #[arg(long, value_name = "file", value_parser = utf8(NAMED_NEXT), help = CONFIG_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) config: Option<String>,
    #[arg(long, value_name = "name", value_parser = controller(), help = CONTROLLER_HELP)]
    #[arg(conflicts_with = "runs")]
    pub(crate) controller: Option<Controller>,
}

#[derive(Args)]
pub(crate) struct Check {
    #[arg(value_name = "entry", required = true, value_parser = entry(), help = ENTRY_HELP)]
    pub(crate) entries: Vec<Entry>,
    #[command(flatten)]
    pub(crate) args: TaskArgs,
    /// The configuration, if any, instead of the machine's.
    #[arg(long, value_name = "file", value_parser = utf8(NAMED_NEXT))]
    pub(crate) config: Option<String>,
}

#[derive(Args)]
pub(crate) struct Fmt {
    /// A `.star` file or directory, skipping `.`-names and symlinks below (default: `.`).
    #[arg(value_name = "path", value_parser = utf8(NAMED_NEXT))]
    pub(crate) paths: Vec<String>,
    /// Name each file that isn't formatted, change none, and fail if there is one.
    #[arg(long)]
    pub(crate) check: bool,
}

const ENTRY_HELP: &str = "A task's entry file";

const CONFIG_HELP: &str = "The configuration to read instead of the machine's";

fn all_help() -> String {
    let (shown, within) = (progress::ENDED_SHOWN, duration(progress::LISTED_FOR));
    format!("List every run, not just the live and the newest {shown} that ended within {within}")
}

fn json_help() -> String {
    let ago = duration(progress::LISTED_FOR);
    format!(
        "Print the listing as JSON: `runs`, each run's row with its whole result, newest first; \
         `older`, the ids of the runs that ended over {ago} ago, which aren't read; and \
         `unlisted`, those that can't be read"
    )
}

fn duration(span: Duration) -> String {
    let seconds = span.as_secs();
    let units = [("a day", "days", 86_400), ("an hour", "hours", 3_600)];
    for (one, many, size) in units.into_iter().chain([("a minute", "minutes", 60)]) {
        if seconds == size {
            return one.to_owned();
        }
        if seconds > size && seconds.is_multiple_of(size) {
            return format!("{} {many}", seconds / size);
        }
    }
    match seconds {
        1 => "a second".to_owned(),
        seconds => format!("{seconds} seconds"),
    }
}

const CONTROLLER_HELP: &str = "The configured controller to reach (default: the only one)";

fn controller() -> impl TypedValueParser<Value = Controller> {
    utf8(", as every controller's name is: name one").try_map(Controller::try_from)
}

pub(crate) struct Job {
    pub(crate) id: RunTag,
    pub(crate) tree: Sha256Digest,
    pub(crate) run: Run,
}

#[derive(Args)]
pub(crate) struct Driver {
    /// The process ID of the `run` that starts the driver.
    #[arg(value_name = "run-pid")]
    pub(crate) run_pid: u32,
    /// The run's id, which `run` mints.
    #[arg(value_name = "id", value_parser = run_tag)]
    pub(crate) id: RunTag,
    #[arg(value_name = "reader", value_parser = reader)]
    pub(crate) reader: Reader,
    /// `run` with its arguments.
    #[arg(last = true, required = true, value_name = "command")]
    pub(crate) run: Vec<OsString>,
}

fn reader(word: &str) -> Result<Reader, &'static str> {
    Reader::from_word(word).ok_or("it is neither `operator` nor `follower`: name one")
}

#[derive(Clone)]
/// A run named by its record's path, which has a `/`, or by its id or a prefix of it.
pub(crate) enum RunName {
    Record(String),
    Prefix(String),
}

fn run_tag(id: &str) -> Result<RunTag, String> {
    RunTag::try_from(id.to_owned())
}

fn tree(hex: &str) -> Result<Sha256Digest, &'static str> {
    Sha256Digest::from_hex(hex)
        .ok_or("it isn't 64 lowercase hexadecimal digits: give the SHA-256 of the tree's manifest")
}

fn run_name() -> impl TypedValueParser<Value = RunName> {
    OsStringValueParser::new().try_map(|run| {
        if run.as_bytes().contains(&b'/') {
            return run.into_string().map(RunName::Record).map_err(|_| {
                "it isn't UTF-8, as the commands that `pumpkin` says to run next name it: name a \
                 record with a UTF-8 path"
            });
        }
        run.into_string().map(RunName::Prefix).map_err(|_| {
            "it isn't UTF-8, as every id is: name an id, a prefix of one, or a record's path, \
             which has a `/`"
        })
    })
}

/// A command line that clap refuses.
pub(crate) struct Refusal {
    pub(crate) error: clap::Error,
    /// The command line that prints the help of the command that was refused.
    pub(crate) help: String,
}

/// Reads `args`, which leave out the program's name, into the command that they ask for.
/// `-h` or `--help` before `--` is answered as [`Command::Help`], and `-V` or `--version` before
/// the command as [`Command::Print`], not refused.
pub(crate) fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, Refusal> {
    let args: Vec<OsString> = args.into_iter().collect();
    let mut cli = command();
    let (first, named) = first_word(&cli, &args);
    let action = (named.as_deref() == Some("controller"))
        .then(|| first.and_then(|at| args.get(at + 1)))
        .flatten()
        .and_then(|word| word.to_str())
        .filter(|word| !word.starts_with('-'))
        .filter(|word| {
            let controller = named.as_deref().and_then(|name| cli.find_subcommand(name));
            controller.is_some_and(|controller| controller.find_subcommand(word).is_some())
        })
        .map(str::to_owned);
    let printing = printed(
        Program::Pumpkin,
        &args,
        first,
        named.as_deref(),
        action.as_deref(),
    );
    if let Some(print) = printing {
        return Ok(print);
    }
    let refusal = |error| Refusal {
        error,
        help: match (&named, &action) {
            (Some(controller), Some(action)) => format!("pumpkin {controller} {action} --help"),
            (Some(name), None) => format!("pumpkin help {name}"),
            (None, _) => "pumpkin help".to_owned(),
        },
    };
    let line = iter::once(OsString::from("pumpkin")).chain(args.iter().cloned());
    let matches = cli.try_get_matches_from_mut(line).map_err(refusal)?;
    let parsed = Parsed::from_arg_matches(&matches).map_err(|error| {
        match named
            .as_deref()
            .and_then(|name| cli.find_subcommand_mut(name))
        {
            Some(command) => refusal(error.format(command)),
            None => refusal(error.format(&mut cli)),
        }
    })?;
    command_of(&mut cli, parsed).map_err(refusal)
}

/// The first word of `args` that isn't a flag, and the name of `cli`'s listed command that it
/// names, if any. `args` are a command line of `cli` without the program's name.
fn first_word(cli: &clap::Command, args: &[OsString]) -> (Option<usize>, Option<String>) {
    let first = args
        .iter()
        .position(|arg| !arg.as_bytes().starts_with(b"-"));
    let named = first.and_then(|at| cli.find_subcommand(&args[at]));
    let named = named.filter(|command| listed(command));
    (first, named.map(|command| command.get_name().to_owned()))
}

/// What `args`, a command line of `program` without its name, ask it to print: the help of the
/// command that `named` and `action` name, for `-h` or `--help` before `--`, or the version, for
/// `-V` or `--version` before the word at `first`.
fn printed(
    program: Program,
    args: &[OsString],
    first: Option<usize>,
    named: Option<&str>,
    action: Option<&str>,
) -> Option<Command> {
    let mut options = args.iter().take_while(|arg| *arg != "--");
    if options.any(|arg| arg == "-h" || arg == "--help") {
        return Some(Command::Help(Help {
            program,
            name: named.map(str::to_owned),
            action: action.map(str::to_owned),
        }));
    }
    let before = &args[..first.unwrap_or(args.len())];
    if before.iter().any(|arg| arg == "-V" || arg == "--version") {
        let version = format!("{} {}\n", program.name(), runtime::BUILD);
        return Some(Command::Print(version.into()));
    }
    None
}

fn command_of(cli: &mut clap::Command, parsed: Parsed) -> Result<Command, clap::Error> {
    Ok(match parsed {
        Parsed::Run(run) => Command::Run(run),
        Parsed::Wait(wait) => Command::Wait(wait),
        Parsed::Ls(ls) => Command::Ls(ls),
        Parsed::Cancel(cancel) => Command::Cancel(cancel),
        Parsed::Reap(reap) => Command::Reap(reap),
        Parsed::Check(check) => Command::Check(check),
        Parsed::Fmt(fmt) => Command::Fmt(fmt),
        Parsed::View(view) => Command::View(view),
        Parsed::Controller {
            action: Action::Boot,
        } => {
            Command::Print("this build leaves lost runs for `pumpkin reap` from a client\n".into())
        }
        Parsed::Controller {
            action: Action::Serve { member },
        } => Command::Serve(member),
        Parsed::Controller {
            action: Action::Job { id, tree, command },
        } => Command::Job(Job {
            id,
            tree,
            run: job_run(cli, command)?,
        }),
        Parsed::Driver(driver) => Command::Driver(driver),
        Parsed::Help { command } => return help_of(cli, Program::Pumpkin, command.as_deref()),
    })
}

fn job_run(cli: &mut clap::Command, command: Vec<OsString>) -> Result<Run, clap::Error> {
    let parsed = parse(command).map_err(|refusal| refusal.error)?;
    parsed.into_run().ok_or_else(|| {
        let problem = "the job's command isn't `run`: give one";
        let controller = cli.find_subcommand_mut("controller");
        match controller.and_then(|it| it.find_subcommand_mut("job")) {
            Some(job) => job.error(ErrorKind::InvalidValue, problem),
            None => cli.error(ErrorKind::InvalidValue, problem),
        }
    })
}

fn help_of(
    cli: &mut clap::Command,
    program: Program,
    name: Option<&str>,
) -> Result<Command, clap::Error> {
    let Some(name) = name else {
        return Ok(Command::Help(Help {
            program,
            name: None,
            action: None,
        }));
    };
    let names: Vec<String> = (cli.get_subcommands())
        .filter(|command| listed(command))
        .map(|command| format!("`{}`", command.get_name()))
        .collect();
    if names.iter().any(|listed| listed.trim_matches('`') == name) {
        return Ok(Command::Help(Help {
            program,
            name: Some(name.to_owned()),
            action: None,
        }));
    }
    let page = match (program, name) {
        (Program::Pumpkin, "config") => "configuration.md",
        (Program::Pumpkin, _) => "running.md",
        (Program::Admin, _) => "controller.md",
    };
    let problem = format!(
        "there is no help for `{name}`: name a command ({}), or read the docs at {}",
        names.join(", "),
        workspace::docs(page)
    );
    Err(match cli.find_subcommand_mut("help") {
        Some(command) => command.error(ErrorKind::InvalidValue, problem),
        None => cli.error(ErrorKind::InvalidValue, problem),
    })
}

fn listed(command: &clap::Command) -> bool {
    !command.is_hide_set() || RARE.contains(&command.get_name())
}

// cargo's palette for its help. rustup uses it too, as clap-cargo's.
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/crates/cargo-util-terminal/src/style.rs#L4-L7
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/src/bin/cargo/cli.rs#L592-L601
// https://github.com/crate-ci/clap-cargo/blob/8c8b15fe2abd24034ae0d8015ba8ec38f3c40591/src/style.rs#L10-L13
// https://github.com/rust-lang/rustup/blob/08f60b0a9f445bf25153692139700a2cbc1a869b/src/cli/rustup_mode.rs#L88
const HEADER: Style = AnsiColor::BrightGreen.on_default().effects(Effects::BOLD);
const LITERAL: Style = AnsiColor::BrightCyan.on_default().effects(Effects::BOLD);
const PLACEHOLDER: Style = AnsiColor::Cyan.on_default();
const STYLES: Styles = Styles::styled()
    .header(HEADER)
    .usage(HEADER)
    .literal(LITERAL)
    .placeholder(PLACEHOLDER);

/// Styles `cli` in cargo's palette. Gives it the flags that `parse` answers, `-h`, `--help`, `-V`
/// and `--version`, in place of clap's own.
fn flagged(cli: clap::Command) -> clap::Command {
    let help = Arg::new("help").short('h').long("help").global(true);
    let help = help.action(ArgAction::SetTrue).help("Print help");
    let version = Arg::new("version").short('V').long("version");
    let version = version.action(ArgAction::SetTrue).help("Print version");
    cli.styles(STYLES)
        .arg(version)
        .arg(help.display_order(usize::MAX))
}

fn command() -> clap::Command {
    let cli = flagged(Parsed::command());
    let rare: Vec<(String, String)> = (cli.get_subcommands())
        .filter(|command| RARE.contains(&command.get_name()))
        .map(|command| {
            let about = command.get_about().map(ToString::to_string);
            (command.get_name().to_owned(), about.unwrap_or_default())
        })
        .collect();
    let width = rare.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    let rows: Vec<String> = (rare.iter())
        .map(|(name, about)| format!("  {LITERAL}{name:width$}{LITERAL:#}  {about}"))
        .collect();
    let rare = format!("{HEADER}Rarely needed:{HEADER:#}\n{}", rows.join("\n"));
    cli.after_help(format!("{rare}\n\n{}", docs("running.md")))
}

const CONTROLLER_PAGE: &str = "providers.md#the-controller";

fn docs(page: &str) -> String {
    format!("{HEADER}Docs:{HEADER:#}\n  {}", workspace::docs(page))
}

fn help(cli: &mut clap::Command, name: Option<&str>, action: Option<&str>) -> StyledStr {
    cli.build();
    match name.and_then(|name| cli.find_subcommand_mut(name)) {
        Some(command) => match action.and_then(|action| command.find_subcommand_mut(action)) {
            Some(action) => action.render_help(),
            None => command.render_help(),
        },
        None => cli.render_help(),
    }
}
