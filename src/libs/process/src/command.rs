//! Commands whose caller states what of this process's environment they get, and their names.

use std::ffi::OsStr;
use std::process::Command;
use std::{env, iter};

#[derive(Clone, Copy, Debug)]
pub enum Environment {
    /// Only the variables named, those that are set.
    Only(&'static [&'static str]),
    /// All of them, a person's tokens included, for the reason that this gives.
    Inherited(&'static str),
}

/// A [`Command`] that runs `program` with what `environment` says of this process's
/// environment: the one way to make a [`Command`] that `.clippy.toml` allows.
pub fn command(program: impl AsRef<OsStr>, environment: Environment) -> Command {
    #[expect(
        clippy::disallowed_methods,
        reason = "the constructor that `.clippy.toml` names, which makes its caller state the \
                  child's environment"
    )]
    let mut command = Command::new(program);
    match environment {
        Environment::Only(names) => {
            command.env_clear();
            let set = names
                .iter()
                .filter_map(|name| Some((name, env::var_os(name)?)));
            command.envs(set);
        }
        Environment::Inherited(_) => {}
    }
    command
}

/// The name that a failure gives `command`: its program and the words after it, up to two, before
/// the first option, as options can be long.
pub fn name(command: &Command) -> String {
    let args =
        (command.get_args().take(2)).take_while(|arg| !arg.as_encoded_bytes().starts_with(b"-"));
    let words: Vec<_> = iter::once(command.get_program())
        .chain(args)
        .map(OsStr::to_string_lossy)
        .collect();
    words.join(" ")
}
