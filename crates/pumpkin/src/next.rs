//! The commands that `pumpkin` says to run next, which end what it says of a run's ending or of
//! a refusal. Each is a line that a POSIX shell runs as it is, with its words quoted where they
//! need to be ([`quoted`]) and its paths absolute; a flag left at its default is left out, as
//! the default is the same for the next command. Where the runs are is always named ([`At`]):
//! without `--runs` or `--controller`, a command goes to the controller that the machine's
//! configuration names, if it names one, even of a run made on this machine. The one bare command
//! is the reap that a controller's boot advises, which a client reads
//! ([`crate::reaping::Reaper::Boot`]).
//!
//! A run is run again from its task's source, with the arguments that started it, as its record
//! keeps them ([`runtime::Record::args`]).

use crate::controller::Name;

/// Where the runs are that a command to run next names, by the flag that names them.
#[derive(Clone, Debug)]
pub(crate) enum At {
    /// A runs directory of this machine's at an absolute path, by `--runs`.
    Runs(String),
    /// A controller's runs, by `--controller`.
    Controller(Name),
}

impl At {
    /// The flag that names where the runs are, with its value, as two words.
    pub(crate) fn flag(&self) -> [String; 2] {
        match self {
            Self::Runs(runs) => ["--runs".to_owned(), runs.clone()],
            Self::Controller(name) => ["--controller".to_owned(), name.to_string()],
        }
    }
}

/// The command that runs a run again, given `args`, the arguments of the `pumpkin run` that
/// started it, each a word, as its record keeps them.
pub(crate) fn run_again(args: &[String]) -> String {
    again("run", args, &[])
}

/// `pumpkin <command>` with `flags`, each argument a word, and then `operands`. An example is
/// `check` of the tasks whose entries are at `operands`, absolute paths.
pub(crate) fn again(command: &str, flags: &[String], operands: &[String]) -> String {
    let words = flags.iter().chain(operands).map(|word| quoted(word));
    format!(
        "pumpkin {command} {}",
        words.collect::<Vec<String>>().join(" ")
    )
}

/// `pumpkin <command>` of the run `id`, or of the runs that `id` gives the prefixes of, where `at`
/// says: `wait`, `cancel` or `ls`.
pub(crate) fn of_run(command: &str, at: &At, id: &str) -> String {
    format!("{} {id}", of_runs(command, at))
}

/// `pumpkin reap` of the runs where `at` says.
pub(crate) fn reap(at: &At) -> String {
    of_runs("reap", at)
}

/// `pumpkin <command>` of the runs where `at` says, such as `ls`.
pub(crate) fn of_runs(command: &str, at: &At) -> String {
    let [flag, value] = at.flag();
    format!("pumpkin {command} {flag} {}", quoted(&value))
}

/// `word` as a POSIX shell reads it back: as it is if every character in it is one that no shell
/// treats specially, and else in single quotes. A word with a newline spans two lines, which a
/// shell still reads as one word.
pub(crate) fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "%+,-./:=@_".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return word.to_owned();
    }
    // A single quote can't be quoted inside single quotes: it ends them, is escaped, and they
    // start again.
    format!("'{}'", word.replace('\'', r"'\''"))
}
