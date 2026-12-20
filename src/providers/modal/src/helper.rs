use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use std::{fmt, fs};

use embedded::Embedded;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stdx::process::{self, Bound, Echo, Failure, Run};
use stdx::{Context as _, Deadline};

use crate::create::{self, Sandboxd};

const CALL_ENVIRONMENT: process::Environment = process::Environment::Only(&["HOME", "PATH"]);

// A call that `uv` runs from its cache starts in about a second, and Modal answers it at once;
// `uv` may first download the lock's packages and an interpreter, which takes seconds more, and
// Modal's SDK retries a lost connection for about a minute, so past two a call is hung:
// https://github.com/modal-labs/modal-client/blob/e2b9471f55b160328439a347c117f87a21ac7b69/py/modal/_utils/grpc_utils.py#L454-L455
pub(crate) const ASK_TIMEOUT: Duration = Duration::from_mins(2);

pub(crate) const EXPECTED: &str = "expected Modal to answer by then";

// Modal pulls the images and builds them within the call, with a role that it assumes through
// STS's `AssumeRoleWithWebIdentity`. It asks for no `DurationSeconds`, so the credentials last
// STS's default of 3600 s, whatever the role allows:
// https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRoleWithWebIdentity.html
// A copy that outlasts them fails. So an import that hasn't ended by then never will. Modal goes
// on with a build whose call was killed, and a later import of the same image waits for that
// build.
pub(crate) const IMPORT_TIMEOUT: Duration = Duration::from_secs(3600);

pub(crate) fn installed() -> Result<PathBuf, String> {
    embedded::path(Embedded::ModalHelper).map_err(|error| {
        format!("Modal is reached through a helper that `pumpkin` embeds: {error}")
    })
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub(crate) struct Profile(String);

impl Profile {
    pub(crate) fn alone_in(&self, read: Vec<u8>) -> Option<toml::Table> {
        let mut file: toml::Table = toml::from_str(&String::from_utf8(read).ok()?).ok()?;
        let table @ toml::Value::Table(_) = file.remove(&self.0)? else {
            return None;
        };
        Some(toml::Table::from_iter([(self.0.clone(), table)]))
    }
}

impl From<&str> for Profile {
    fn from(name: &str) -> Self {
        Self(name.to_owned())
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "PathBuf")]
pub(crate) struct ConfigFile(PathBuf);

impl TryFrom<PathBuf> for ConfigFile {
    type Error = String;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        if !path.is_absolute() {
            return Err(format!(
                "`{}` is not an absolute path: name Modal's configuration file by one",
                path.display()
            ));
        }
        Ok(Self(path))
    }
}

impl ConfigFile {
    pub(crate) fn present(&self, profile: &Profile) -> Result<(), String> {
        let path = &self.0;
        if path.try_exists().context(path.display())? {
            return Ok(());
        }
        Err(format!(
            "Modal's configuration file {} for profile `{profile}` is missing: name one that holds \
             the profile's token, or, in a job on a controller, where it is what the client sends, \
             write the token in the client's `~/.modal.toml`, as `MODAL_PROFILE={profile} modal \
             token new` does",
            path.display()
        ))
    }
}

#[derive(Serialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub(crate) enum Request<'a> {
    Ready,
    Import {
        references: Vec<&'a str>,
        secret: Option<&'a str>,
        sandboxd: Option<Sandboxd<'a>>,
    },
    Create(create::Request<'a>),
    Fill(create::Fill<'a>),
    Held {
        image: &'a str,
    },
    List {
        run: &'a str,
    },
    Delete {
        run: &'a str,
        ids: Vec<&'a str>,
    },
    Console {
        run: &'a str,
        id: &'a str,
    },
}

impl Request<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Import { .. } => "import",
            Self::Create(_) => "create",
            Self::Fill(_) => "fill",
            Self::Held { .. } => "held",
            Self::List { .. } => "list",
            Self::Delete { .. } => "delete",
            Self::Console { .. } => "console",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Environment {
    #[serde(deserialize_with = "required")]
    name: String,
    #[serde(deserialize_with = "required")]
    id: String,
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` ({})", self.name, self.id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    #[serde(deserialize_with = "required")]
    pub(crate) workspace: String,
    pub(crate) environment: Environment,
}

fn required<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("expected a nonempty string"));
    }
    Ok(value)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Answer<T> {
    Ok(T),
    Error(String),
    Refused(String),
}

#[derive(Debug)]
pub(crate) struct Script {
    path: PathBuf,
    dir: PathBuf,
    profile: Profile,
    config: Option<ConfigFile>,
}

impl Script {
    pub(crate) fn new(
        script: &Path,
        dir: &Path,
        profile: Profile,
        config: Option<ConfigFile>,
    ) -> Self {
        Self {
            path: script.to_owned(),
            dir: dir.to_owned(),
            profile,
            config,
        }
    }

    pub(crate) fn identify(&self) -> Result<Identity, String> {
        let call = self.prepare(&Request::Ready, None)?;
        call.run(Deadline::after(ASK_TIMEOUT), EXPECTED)
    }

    pub(crate) fn identify_recorded(&self, environment: &Environment) -> Result<Identity, String> {
        let call = self.prepare(&Request::Ready, Some(environment))?;
        call.run(Deadline::after(ASK_TIMEOUT), EXPECTED)
    }

    fn prepare(
        &self,
        request: &Request<'_>,
        environment: Option<&Environment>,
    ) -> Result<Call, String> {
        let Ok(input) = serde_json::to_value(request) else {
            unreachable!("a request holds nothing that serde_json fails to write")
        };
        let temp = self.dir.join("tmp");
        fs::create_dir_all(&temp).context(temp.display())?;
        let mut uv = stdx::process::command("uv", CALL_ENVIRONMENT);
        uv.env("UV_CACHE_DIR", self.dir.join("uv"))
            .env("UV_PYTHON_INSTALL_DIR", self.dir.join("python"))
            .env("TMPDIR", temp);
        uv.env("MODAL_PROFILE", &self.profile.0);
        if let Some(ConfigFile(config)) = &self.config {
            uv.env("MODAL_CONFIG_PATH", config);
        }
        if let Some(environment) = environment {
            uv.env("MODAL_ENVIRONMENT", &environment.name)
                .env("PUMPKIN_MODAL_ENVIRONMENT_ID", &environment.id);
        }
        uv.args(["run", "--frozen", "--quiet", "--no-config", "--script"]);
        uv.arg(&self.path);
        Ok(Call {
            name: request.name(),
            uv,
            input: input.to_string(),
        })
    }
}

#[derive(Debug)]
pub(crate) struct Helper {
    pub(crate) script: Script,
    pub(crate) environment: Environment,
}

impl Helper {
    pub(crate) fn call<T: DeserializeOwned>(
        &self,
        request: &Request<'_>,
        by: Deadline,
    ) -> Result<T, String> {
        self.call_expecting(request, by, EXPECTED)
    }

    pub(crate) fn call_expecting<T: DeserializeOwned>(
        &self,
        request: &Request<'_>,
        by: Deadline,
        expected: &str,
    ) -> Result<T, String> {
        let call = self.script.prepare(request, Some(&self.environment))?;
        call.run(by, expected)
    }
}

struct Call {
    name: &'static str,
    uv: Command,
    input: String,
}

impl Call {
    fn run<T: DeserializeOwned>(mut self, by: Deadline, expected: &str) -> Result<T, String> {
        let how = Run::new(Bound::By(by), Echo::Silent).input(self.input.as_bytes());
        answer(self.name, stdx::process::run(&mut self.uv, how), expected)
    }
}

fn answer<T: DeserializeOwned>(
    call: &str,
    output: Result<Output, Failure>,
    expected: &str,
) -> Result<T, String> {
    let output = output.map_err(|failure| {
        let failed = match failure {
            Failure::Unended { started: true, .. } => {
                format!("{}: {expected}", failure.unadvised())
            }
            Failure::Unended { started: false, .. } => failure.unadvised(),
            Failure::Unstarted { .. } | Failure::Unwatched { .. } | Failure::Exited { .. } => {
                failure.to_string()
            }
        };
        format!("the Modal helper's `{call}`: {failed}")
    })?;
    match serde_json::from_slice::<Answer<T>>(&output.stdout) {
        Ok(Answer::Ok(answer)) => Ok(answer),
        Ok(Answer::Error(reported)) => Err(format!(
            "Modal refused the helper's `{call}`: {}: fix what Modal reports",
            reported.trim_end_matches('.')
        )),
        Ok(Answer::Refused(why)) => Err(format!("the Modal helper's `{call}`: {why}")),
        Err(error) => Err(format!(
            "the Modal helper's `{call}` printed what isn't its answer: {error}: expected \
             `{{\"ok\": …}}`, of the form the call returns, `{{\"error\": \"…\"}}` or \
             `{{\"refused\": \"…\"}}`"
        )),
    }
}
