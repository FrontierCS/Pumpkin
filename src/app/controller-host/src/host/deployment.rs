use std::fs;
use std::path::Path;
use std::time::Duration;

use process::{Bound, Environment, Run};
use schema::ir::Argv;
use serde::Deserialize;

const FILE: &str = "/etc/pumpkin/controller.toml";

const TIMEOUT: Duration = Duration::from_mins(2);

#[derive(Deserialize)]
pub struct Deployment {
    settings: Argv,
    members: Argv,
    #[serde(default)]
    pub own_machine: bool,
    /// Only the install refuses these, as a job of an older build reads the file too.
    #[serde(flatten)]
    unknown: toml::Table,
}

impl Deployment {
    pub fn exists() -> bool {
        !matches!(Path::new(FILE).try_exists(), Ok(false))
    }

    pub fn read() -> Result<Self, String> {
        let text = fs::read_to_string(FILE).map_err(|error| {
            format!(
                "{FILE}: {error}: the controller's admin updates its deployment to this release, \
                 which writes it"
            )
        })?;
        toml::from_str(&text).map_err(|error| {
            format!(
                "{FILE} is refused: {}: the controller's admin corrects it, as {} says what it \
                 holds",
                error.to_string().trim_end(),
                workspace::docs("controller.md")
            )
        })
    }

    pub fn refuse_unknown(&self) -> Result<(), String> {
        let unknown = self.unknown.keys().map(|key| format!("`{key}`"));
        let unknown: Vec<String> = unknown.collect();
        if unknown.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{FILE} holds {}, which this release doesn't know: correct or remove each, or install \
             the release that its deployment is of",
            unknown.join(", ")
        ))
    }

    pub fn owned() -> Result<Self, String> {
        let deployment = Self::read()?;
        if !deployment.own_machine {
            return Err(format!(
                "the controller neither stops nor updates itself here, as {FILE} doesn't set \
                 `own_machine`: its deployment's guide says how to do either"
            ));
        }
        Ok(deployment)
    }

    pub fn settings(&self, timeout: Option<Duration>) -> Result<String, String> {
        printed(&self.settings, timeout.unwrap_or(TIMEOUT)).map_err(|error| {
            format!(
                "reading the controller's settings, by the command that {FILE} names, failed: \
                 {error}; the controller's admin mends that"
            )
        })
    }

    pub fn members(&self) -> Result<String, String> {
        printed(&self.members, TIMEOUT)
    }
}

fn printed(command: &Argv, timeout: Duration) -> Result<String, String> {
    let mut run = process::command(command.program(), Environment::Only(&["PATH"]));
    let output = process::run(run.args(command.args()), Run::new(Bound::Within(timeout)));
    process::printed(output.map_err(|failure| failure.to_string())?)
}
