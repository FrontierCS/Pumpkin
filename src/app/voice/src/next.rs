#[derive(Clone, Debug)]
pub enum At {
    Runs(String),
    Controller {
        config: Option<String>,
        name: String,
    },
}

impl At {
    pub fn flags(&self) -> Vec<String> {
        match self {
            Self::Runs(runs) => vec!["--runs".to_owned(), runs.clone()],
            Self::Controller { config, name } => {
                let config = config
                    .iter()
                    .flat_map(|config| ["--config", config.as_str()]);
                let flags = config.chain(["--controller", name.as_str()]);
                flags.map(str::to_owned).collect()
            }
        }
    }
}

pub fn run_again(args: &[String]) -> String {
    again("run", args, &[])
}

pub fn again(command: &str, flags: &[String], operands: &[String]) -> String {
    let words = flags.iter().chain(operands).map(|word| quoted(word));
    format!(
        "pumpkin {command} {}",
        words.collect::<Vec<String>>().join(" ")
    )
}

pub fn of_run(command: &str, at: &At, id: &str) -> String {
    format!("{} {id}", of_runs(command, at))
}

pub fn reap(at: &At) -> String {
    of_runs("reap", at)
}

pub fn of_runs(command: &str, at: &At) -> String {
    again(command, &at.flags(), &[])
}

pub fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "%+,-./:=@_".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}
