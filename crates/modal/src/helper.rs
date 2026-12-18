//! The helper, `pumpkin-modal.py`, through which the provider makes each call on Modal: a Python
//! program on Modal's SDK, which `uv` runs once for each call, with the packages that the lock
//! beside it pins (`uv run --frozen --script`), so that every call runs the same SDK.
//!
//! A call's [`Request`] goes to the helper's standard input as JSON, and its answer comes on its
//! standard output, `{"ok": …}` or `{"error": "…"}`, which is what Modal reported. Each call is
//! killed if it hasn't ended by the deadline its caller gives.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use std::{fmt, fs};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stdx::process::{self, Bound, Echo, Failure, Run};
use stdx::{Context as _, Deadline};

use crate::create::{self, Sandboxd};

// `HOME` is where Modal's own configuration lies, and `PATH` where `uv` is. No variable of Modal's
// or of `uv`'s, such as `MODAL_TOKEN_ID` or `UV_INDEX`, steers the helper to another workspace or
// to other packages.
const CALL_ENVIRONMENT: process::Environment = process::Environment::Only(&["HOME", "PATH"]);

// A call that `uv` runs from its cache starts in about a second, and Modal answers it at once;
// `uv` may first download the lock's packages and an interpreter, which takes seconds more, and
// Modal's SDK retries a lost connection for about a minute, so past two a call is hung:
// https://github.com/modal-labs/modal-client/blob/e2b9471f55b160328439a347c117f87a21ac7b69/py/modal/_utils/grpc_utils.py#L454-L455
pub(crate) const ASK_TIMEOUT: Duration = Duration::from_mins(2);

/// What a call says of a helper killed at its deadline, unless its caller knows more.
pub(crate) const EXPECTED: &str = "expected Modal to answer by then";

// Modal pulls the images and builds them within the call, with a role that it assumes through
// STS's `AssumeRoleWithWebIdentity`. It asks for no `DurationSeconds`, so the credentials last
// STS's default of 3600 s, whatever the role allows:
// https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRoleWithWebIdentity.html
// A copy that outlasts them fails. So an import that hasn't ended by then never will. Modal goes
// on with a build whose call was killed, and a later import of the same image waits for that
// build.
pub(crate) const IMPORT_TIMEOUT: Duration = Duration::from_secs(3600);

/// The helper beside the `pumpkin` executable at `pumpkin`, where an install holds it with its
/// lock.
pub fn helper_beside(pumpkin: &Path) -> Result<PathBuf, String> {
    let helper = pumpkin.with_file_name(install::File::ModalHelper.name());
    let lock = pumpkin.with_file_name(install::File::ModalLock.name());
    for file in [&helper, &lock] {
        if !file.is_file() {
            return Err(format!(
                "{} doesn't exist: expected Modal's helper and its lock beside `pumpkin`, as \
                 `cargo xtask build` puts them",
                file.display()
            ));
        }
    }
    Ok(helper)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
// The name of a profile in Modal's configuration file, which Modal refuses if the file lacks it.
pub(crate) struct Profile(String);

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
        // Modal's SDK reads it from wherever the helper runs, so a relative path would name
        // another file there.
        if !path.is_absolute() {
            return Err(format!(
                "`{}` is not an absolute path: name Modal's configuration file by one",
                path.display()
            ));
        }
        Ok(Self(path))
    }
}

/// A call of the helper, which it reads on its standard input as JSON, `call` naming it.
#[derive(Serialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub(crate) enum Request<'a> {
    /// Answers the workspace that the profile reaches, and the environment that the call names, or
    /// else the profile's default.
    Ready,
    /// Imports the image at each of `references`, a reference by digest, using the named Modal
    /// secret when given. With `sandboxd`, it builds that into each. Answers their ids, in the
    /// order of `references`.
    Import {
        references: Vec<&'a str>,
        secret: Option<&'a str>,
        sandboxd: Option<Sandboxd<'a>>,
    },
    /// Creates a sandbox, and answers its id, its tunnels and the phases of the create that it
    /// timed.
    Create(create::Request<'a>),
    /// Fills an image with an asset's files, and answers its id.
    Fill(create::Fill<'a>),
    /// Whether Modal holds the image whose id is `image`: false once it is deleted.
    Held { image: &'a str },
    /// The sandboxes of `run` that haven't finished, each with whether it has ended.
    List { run: &'a str },
    /// Terminates each of `run`'s sandboxes that `ids` name, and answers why each that failed did.
    Delete { run: &'a str, ids: Vec<&'a str> },
    /// The end of what sandbox `id` of `run` has printed.
    Console { run: &'a str, id: &'a str },
}

/// A Modal environment, by its name and ID. The SDK finds an environment by name alone, so the ID
/// tells the run's environment from one that replaced it under the same name, which holds none of
/// the run's sandboxes.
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
}

/// The helper at `script`, with its lock beside it, run with a profile, of a configuration file if
/// not Modal's default. What `uv` fetches, its cache and the Pythons it downloads, and the
/// temporary files of `uv` and the helper, go under `dir`.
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

    /// The workspace that the profile reaches and the environment that it defaults to.
    pub(crate) fn identify(&self) -> Result<Identity, String> {
        let call = self.prepare(&Request::Ready, None)?;
        call.run(Deadline::after(ASK_TIMEOUT), EXPECTED)
    }

    /// The workspace that the profile reaches and the environment there of `environment`'s name.
    pub(crate) fn identify_recorded(&self, environment: &Environment) -> Result<Identity, String> {
        let call = self.prepare(&Request::Ready, Some(environment))?;
        call.run(Deadline::after(ASK_TIMEOUT), EXPECTED)
    }

    fn prepare(
        &self,
        request: &Request<'_>,
        environment: Option<&Environment>,
    ) -> Result<Call, String> {
        // A request derives its `Serialize`, of strings, numbers, and lists of them. Its one map
        // has strings as its keys (`create::Start`).
        let Ok(input) = serde_json::to_value(request) else {
            unreachable!("a request holds nothing that serde_json fails to write")
        };
        let name = input["call"].as_str().unwrap_or_default().to_owned();
        // Python's `tempfile` takes another directory, such as `/tmp`, for one that is missing.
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
            // Steers `Environment.from_context`, `App.lookup` and `Secret.from_name` to it.
            uv.env("MODAL_ENVIRONMENT", &environment.name)
                .env("PUMPKIN_MODAL_ENVIRONMENT_ID", &environment.id);
        }
        // Runs the lock file beside the script as it is, and reads no `uv` configuration.
        uv.args(["run", "--frozen", "--quiet", "--no-config", "--script"]);
        uv.arg(&self.path);
        Ok(Call {
            name,
            uv,
            input: input.to_string(),
        })
    }
}

/// A [`Script`] pinned to the environment that the provider recorded: each call names it, and the
/// helper checks its ID before it looks up Pumpkin's App.
#[derive(Debug)]
pub(crate) struct Helper {
    pub(crate) script: Script,
    pub(crate) environment: Environment,
}

impl Helper {
    /// Makes `request` and returns the helper's answer, a `T`, or kills the helper if it hasn't
    /// ended by `by`.
    pub(crate) fn call<T: DeserializeOwned>(
        &self,
        request: &Request<'_>,
        by: Deadline,
    ) -> Result<T, String> {
        self.call_expecting(request, by, EXPECTED)
    }

    /// Makes `request` as [`call`](Self::call) does, and says `expected` of a helper that it
    /// killed at `by`.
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

/// A call of the helper, `name`, ready to run: `uv` reads `input` on its standard input.
struct Call {
    name: String,
    uv: Command,
    input: String,
}

impl Call {
    /// The helper's answer, a `T`, or an error once it is killed at `by`, saying `expected` of it.
    fn run<T: DeserializeOwned>(mut self, by: Deadline, expected: &str) -> Result<T, String> {
        let how = Run::new(Bound::By(by), Echo::Silent).input(self.input.as_bytes());
        answer(&self.name, stdx::process::run(&mut self.uv, how), expected)
    }
}

/// The answer, a `T`, of the helper's call `call` from how its run ended, saying `expected` of a
/// helper killed at its deadline.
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
            // Only the caller, which chose the deadline, can say what to do.
            Failure::Unended { started: false, .. } => failure.unadvised(),
            Failure::Unstarted { .. } | Failure::Unwatched { .. } | Failure::Exited { .. } => {
                failure.to_string()
            }
        };
        format!("the Modal helper's `{call}`: {failed}")
    })?;
    match serde_json::from_slice::<Answer<T>>(&output.stdout) {
        Ok(Answer::Ok(answer)) => Ok(answer),
        // Modal's messages may end with a period, which the error's own punctuation follows.
        Ok(Answer::Error(reported)) => Err(format!(
            "Modal refused the helper's `{call}`: {}: fix what Modal reports",
            reported.trim_end_matches('.')
        )),
        Err(error) => Err(format!(
            "the Modal helper's `{call}` printed what isn't its answer: {error}: expected \
             `{{\"ok\": …}}`, of the form the call returns, or `{{\"error\": \"…\"}}`"
        )),
    }
}
