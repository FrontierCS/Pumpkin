use std::env;
use std::path::PathBuf;
use std::sync::LazyLock;

#[derive(Clone, Debug)]
pub enum At {
    Runs(String),
    Controller {
        program: String,
        config: Option<String>,
        name: String,
    },
}

impl At {
    fn program(&self) -> &str {
        match self {
            Self::Controller { program, .. } => program,
            Self::Runs(_) => &PROGRAM,
        }
    }

    pub fn flags(&self) -> Vec<String> {
        match self {
            Self::Runs(runs) => vec!["--runs".to_owned(), runs.clone()],
            Self::Controller { config, name, .. } => {
                let config = config
                    .iter()
                    .flat_map(|config| ["--config", config.as_str()]);
                let flags = config.chain(["--controller", name.as_str()]);
                flags.map(str::to_owned).collect()
            }
        }
    }
}

pub fn program() -> String {
    PROGRAM.clone()
}

pub fn run_again(args: &[String]) -> String {
    command(&PROGRAM, "run", args, &[])
}

pub fn again(action: &str, flags: &[String], operands: &[String]) -> String {
    command(&PROGRAM, action, flags, operands)
}

pub fn of_run(action: &str, at: &At, id: &str) -> String {
    format!("{} {id}", command(at.program(), action, &at.flags(), &[]))
}

pub fn reap(at: &At) -> String {
    command(at.program(), "reap", &at.flags(), &[])
}

pub fn of_runs(action: &str, at: &At) -> String {
    command(at.program(), action, &at.flags(), &[])
}

pub fn quoted(word: &str) -> String {
    quote(word)
}

// Only the launcher sets up the workspace for a binary shared by several installations.
static PROGRAM: LazyLock<String> = LazyLock::new(|| {
    let printable = |path: PathBuf| {
        let path = path.into_os_string().into_string().ok()?;
        (!path.chars().any(|c| c.is_control() && c != '\t')).then_some(path)
    };
    let executable = |path: &PathBuf| path.is_absolute() && path.is_file();
    env::var_os("PUMPKIN_LAUNCHER")
        .map(PathBuf::from)
        .filter(executable)
        .and_then(printable)
        .or_else(|| env::current_exe().ok().and_then(printable))
        // The user may have reached a non-UTF-8 directory through a printable symlink.
        .or_else(|| {
            env::args_os()
                .next()
                .map(PathBuf::from)
                .filter(executable)
                .and_then(printable)
        })
        .unwrap_or_else(|| "./pumpkin".to_owned())
});

fn command(program: &str, action: &str, flags: &[String], operands: &[String]) -> String {
    let mut line = format!("{} {action}", quote(program));
    for word in flags.iter().chain(operands) {
        line.push(' ');
        line.push_str(&quote(word));
    }
    line
}

fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "%+,-./:=@_".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return word.to_owned();
    }
    // Fish treats a pair of backslashes inside single quotes as one.
    let mut out = String::from("'");
    for c in word.chars() {
        match c {
            '\'' => out.push_str(r"'\''"),
            '\\' => out.push_str(r"'\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}
