//! The helper, `pumpkin-modal.py`, through which the provider makes each call on Modal: a Python
//! program on Modal's SDK, which `uv` runs once for each call, with the packages that the lock
//! beside it pins (`uv run --frozen --script`), so that every call runs the same SDK.
//!
//! A call's [`Request`] goes to the helper's standard input as JSON, and its answer comes on its
//! standard output. A create can also report that it stopped before calling the SDK's
//! Sandbox.create. Each call is killed if it hasn't ended by the deadline its caller gives.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use provider::command::{self, Cause, Command, Job, Lookup, Output, Pending, Step};
use provider::{Created, Listened, RunTag, SandboxId};
use schema::ir::Name;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
#[cfg(all(target_os = "linux", feature = "live"))]
use stdx::{Context as _, Deadline};

use crate::{Settings, create};

// `HOME` is where Modal's own configuration lies, and `PATH` where `uv` is. No variable of Modal's
// or of `uv`'s, such as `MODAL_TOKEN_ID` or `UV_INDEX`, steers the helper to another workspace or
// to other packages.
const CALL_ENVIRONMENT: &[&str] = &["HOME", "PATH"];

// A call that `uv` runs from its cache starts in about a second, and Modal answers it at once;
// `uv` may first download the lock's packages and an interpreter, which takes seconds more, and
// Modal's SDK retries a lost connection for about a minute, so past two a call is hung:
// https://github.com/modal-labs/modal-client/blob/dbb24aba92e2c6c4fa8a123234813cfa48e09b0b/py/modal/_utils/grpc_utils.py#L427-L428
pub(crate) const ASK_TIMEOUT: Duration = Duration::from_mins(2);

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub(super) struct Id(pub SandboxId);

impl Id {
    pub(super) fn accepts(id: &str) -> bool {
        id.strip_prefix("sb-")
            .is_some_and(|suffix| !suffix.is_empty())
    }
}

impl TryFrom<String> for Id {
    type Error = String;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if !Self::accepts(&id) {
            return Err("Modal returned an invalid sandbox ID".into());
        }
        Ok(Self(id.into()))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
// The name of a profile in Modal's configuration file, which Modal refuses if the file lacks it.
pub(crate) struct Profile(String);

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "PathBuf")]
pub(crate) struct ConfigFile(PathBuf);

impl TryFrom<PathBuf> for ConfigFile {
    type Error = String;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        // The helper runs on Linux even when a different host simulates the driver.
        if !path.as_os_str().as_encoded_bytes().starts_with(b"/") {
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
    /// Resolves the workspace and effective environment without creating an App.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Ready,
    /// Imports the image at each of `references`, a reference by digest, using the named Modal
    /// secret when given. With `sandboxd`, it builds that into each. Answers their ids, in the
    /// order of `references`.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Import {
        references: &'a [String],
        secret: Option<&'a str>,
        sandboxd: Option<create::Sandboxd<'a>>,
    },
    Create(&'a create::Request<'a>),
    Setup {
        id: &'a str,
        #[serde(flatten)]
        setup: &'a create::Setup,
    },
    /// IDs matching both tags used at launch. The name is only unique within the run.
    Locate {
        run: &'a str,
        name: &'a str,
    },
    #[cfg(all(target_os = "linux", feature = "live"))]
    StartFill {
        run: &'a str,
        name: &'a str,
        #[serde(flatten)]
        sandbox: &'a crate::assets::Sandbox,
    },
    #[cfg(all(target_os = "linux", feature = "live"))]
    Fill {
        id: &'a str,
        run: &'a str,
        name: &'a str,
        #[serde(flatten)]
        download: &'a crate::assets::Download,
        files: &'a [crate::assets::Fetched<'a>],
    },
    /// Whether Modal holds the image whose id is `image`: false once it is deleted.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Held {
        image: &'a str,
    },
    /// IDs still listed for this run.
    List {
        run: &'a str,
    },
    /// Watched IDs with a confirmed exit.
    Ended {
        run: &'a str,
        ids: Vec<&'a str>,
    },
    /// Terminates each of `run`'s sandboxes that `ids` name, and answers why each that failed did.
    Delete {
        run: &'a str,
        ids: Vec<&'a str>,
    },
    /// The end of what sandbox `id` of `run` has printed.
    Console {
        run: &'a str,
        id: &'a str,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Answer<T> {
    Ok(T),
    Error(String),
    Unsent(#[serde(deserialize_with = "required")] String),
}

/// The helper at `script`, with its lock beside it, run with a profile, of a configuration file if
/// not Modal's default. What `uv` fetches, its cache and the Pythons it downloads, and the
/// temporary files of `uv` and the helper, go under `dir`.
#[derive(Debug)]
pub(super) struct Script {
    path: PathBuf,
    dir: PathBuf,
    profile: Profile,
    config: Option<ConfigFile>,
}

#[cfg(all(target_os = "linux", feature = "live"))]
#[derive(Clone, Copy)]
pub(super) enum Workspace<'a> {
    Current,
    Recorded(Option<&'a Environment>),
}

impl Script {
    pub(super) fn new(
        settings: &Settings,
        script: &Path,
        dir: &Path,
        config: Option<ConfigFile>,
    ) -> Self {
        Self {
            path: script.to_owned(),
            dir: dir.to_owned(),
            profile: settings.profile.clone(),
            config: config.or_else(|| settings.config.clone()),
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(super) fn identify(&self, workspace: Workspace<'_>) -> Result<Identity, String> {
        // Python's tempfile silently falls back to another directory if TMPDIR is missing.
        let temp = self.dir.join("tmp");
        std::fs::create_dir_all(&temp).context(temp.display())?;
        let request = Request::Ready;
        let command = |env| self.command(request.encode(), ASK_TIMEOUT, env);
        let output = match workspace {
            Workspace::Current => {
                command::execute_interruptible(&command(None), Duration::ZERO, &|| {
                    stdx::signal::caught().is_some()
                })
                .ok_or("checking the Modal workspace was interrupted")?
            }
            Workspace::Recorded(env) => command::execute(&command(env), Duration::ZERO),
        };
        answer(request.name(), output, EXPECTED)
    }

    fn command(&self, input: Vec<u8>, by: Duration, environment: Option<&Environment>) -> Command {
        let mut env = vec![
            ("UV_CACHE_DIR".into(), self.dir.join("uv").into_os_string()),
            (
                "UV_PYTHON_INSTALL_DIR".into(),
                self.dir.join("python").into_os_string(),
            ),
            ("TMPDIR".into(), self.dir.join("tmp").into_os_string()),
            ("MODAL_PROFILE".into(), self.profile.0.clone().into()),
        ];
        if let Some(ConfigFile(config)) = &self.config {
            env.push(("MODAL_CONFIG_PATH".into(), config.into()));
        }
        if let Some(environment) = environment {
            // The SDK also reads this setting for Sandbox.list and named secrets.
            env.push(("MODAL_ENVIRONMENT".into(), environment.name.clone().into()));
            env.push((
                "PUMPKIN_MODAL_ENVIRONMENT_ID".into(),
                environment.id.clone().into(),
            ));
        }
        let mut arguments = ["run", "--frozen", "--quiet", "--no-config", "--script"]
            .map(OsString::from)
            .to_vec();
        arguments.push(self.path.clone().into_os_string());
        Command {
            program: "uv",
            arguments,
            retain_env: CALL_ENVIRONMENT,
            env,
            input: Some(input),
            by,
        }
    }
}

/// The SDK resolves names within a workspace. A replacement environment
/// with the same name must not inherit a run's inventory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    #[serde(deserialize_with = "required")]
    name: String,
    #[serde(deserialize_with = "required")]
    id: String,
}

fn required<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("expected a nonempty string"));
    }
    Ok(value)
}

#[cfg(all(target_os = "linux", feature = "live"))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    #[serde(deserialize_with = "required")]
    pub(super) workspace: String,
    pub(super) environment: Environment,
}

#[derive(Debug)]
pub(crate) struct Helper {
    pub(super) script: Script,
    pub(super) environment: Environment,
}

impl Helper {
    fn command(&self, input: Vec<u8>, by: Duration) -> Command {
        self.script.command(input, by, Some(&self.environment))
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(super) fn publish<T: DeserializeOwned>(
        &self,
        request: &Request<'_>,
        by: Deadline,
        expected: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<T, provider::PublishError> {
        let input = request.encode();
        let command = self.command(input, by.remaining().unwrap_or_default());
        let output = command::execute_interruptible(&command, Duration::ZERO, interrupted)
            .ok_or(provider::PublishError::Interrupted)?;
        answer(request.name(), output, expected).map_err(provider::PublishError::Failed)
    }

    pub(crate) fn pending<T: DeserializeOwned, U: 'static>(
        &self,
        request: &Request<'_>,
        timeout: Duration,
        finish: impl FnOnce(Result<T, String>) -> U + 'static,
    ) -> Pending<'_, U> {
        let call = request.name();
        let input = request.encode();
        command::call(
            timeout,
            move |by| self.command(input, by),
            move |output| finish(answer(call, output, EXPECTED)),
        )
    }

    pub(super) fn start<'a, S: Setup + 'a>(
        &'a self,
        request: &Request<'_>,
        began: Duration,
        create_by: Duration,
        by: Duration,
        setup: S,
    ) -> Pending<'a, Result<S::Ready, String>> {
        Box::new(Launch {
            helper: self,
            began,
            by,
            setup,
            phase: Phase::Create(self.command(request.encode(), create_by), request.name()),
        })
    }

    pub(super) fn locating(
        &self,
        run: &RunTag,
        name: &Name,
    ) -> Pending<'_, Result<SandboxId, String>> {
        let run = run.as_str();
        let request = Request::Locate {
            run,
            name: name.as_str(),
        };
        let call = request.name();
        let input = request.encode();
        let expired = format!("Modal has not confirmed sandbox `{name}` for run `{run}`");
        let mut ambiguous =
            format!("Modal lists multiple sandboxes named `{name}` for run `{run}`");
        command::locate(
            Duration::from_secs(30),
            expired,
            move |by| self.command(input.clone(), by),
            move |output| {
                let ids: Vec<Id> = answer(call, output, EXPECTED)?;
                match ids.as_slice() {
                    [] => Ok(Lookup::RetryAfter(Duration::from_secs(2))),
                    [id] => Ok(Lookup::Found(id.0.clone())),
                    _ => Err(std::mem::take(&mut ambiguous)),
                }
            },
        )
    }
}

pub(super) trait Setup {
    type Ready;
    fn request<'a>(&'a self, id: &'a str) -> Request<'a>;
    fn finish(&self, created: Created, output: Output) -> Result<Self::Ready, String>;
}

pub(super) struct Role {
    pub setup: create::Setup,
    pub began: Duration,
    pub relayed: bool,
}

impl Setup for Role {
    type Ready = Listened;

    fn request<'a>(&'a self, id: &'a str) -> Request<'a> {
        Request::Setup {
            id,
            setup: &self.setup,
        }
    }

    fn finish(&self, created: Created, output: Output) -> Result<Listened, String> {
        let ready: create::Ready = answer("setup", output, EXPECTED).map_err(|why| {
            format!(
                "setting up Modal sandbox {} failed: {why}",
                created.id.as_str()
            )
        })?;
        ready.listened(created, self.began, self.relayed)
    }
}

struct Launch<'a, S> {
    helper: &'a Helper,
    began: Duration,
    by: Duration,
    setup: S,
    phase: Phase,
}

enum Phase {
    Create(Command, &'static str),
    Creating(&'static str),
    Unsent(String),
    Claimed(create::Made),
    SettingUp(Created),
    Finished,
}

impl<S: Setup> Job<Result<S::Ready, String>> for Launch<'_, S> {
    fn step(&mut self, _: Duration, output: Option<Output>) -> Step<Result<S::Ready, String>> {
        self.advance(output)
            .unwrap_or_else(|why| Step::Done(Err(why)))
    }
}

impl<S: Setup> Launch<'_, S> {
    fn advance(
        &mut self,
        output: Option<Output>,
    ) -> Result<Step<Result<S::Ready, String>>, String> {
        let phase = std::mem::replace(&mut self.phase, Phase::Finished);
        let next = match (phase, output) {
            (Phase::Create(command, call), None) => {
                self.phase = Phase::Creating(call);
                Step::Run(command)
            }
            (Phase::Creating(call), Some(output)) => {
                let made: create::Made = match reply(call, output, EXPECTED) {
                    Answer::Unsent(why) => {
                        self.phase = Phase::Unsent(why);
                        return Ok(Step::Unsent);
                    }
                    Answer::Error(error) => {
                        return Err(format!(
                            "{error}. A lost reply can leave cleanup pending if Modal cannot \
                             find the sandbox by its run and launch tags"
                        ));
                    }
                    Answer::Ok(made) => made,
                };
                let id = made.id.0.clone();
                self.phase = Phase::Claimed(made);
                Step::Claim(id)
            }
            (Phase::Unsent(why), None) => return Err(why),
            (Phase::Claimed(made), None) => {
                let created = made.created(self.began)?;
                let input = self.setup.request(created.id.as_str()).encode();
                self.phase = Phase::SettingUp(created);
                Step::Setup(self.helper.command(input, self.by))
            }
            (Phase::SettingUp(created), Some(output)) => {
                Step::Done(self.setup.finish(created, output))
            }
            _ => unreachable!("only dispatched commands take one reply"),
        };
        Ok(next)
    }
}

impl Request<'_> {
    fn name(&self) -> &'static str {
        match self {
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Ready => "ready",
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Import { .. } => "import",
            Self::Create(_) => "create",
            Self::Setup { .. } => "setup",
            Self::Locate { .. } => "locate",
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::StartFill { .. } => "start_fill",
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Fill { .. } => "fill",
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Held { .. } => "held",
            Self::List { .. } => "list",
            Self::Ended { .. } => "ended",
            Self::Delete { .. } => "delete",
            Self::Console { .. } => "console",
        }
    }

    fn encode(&self) -> Vec<u8> {
        let Ok(input) = serde_json::to_vec(self) else {
            unreachable!("helper requests hold JSON values and all map keys are strings")
        };
        input
    }
}

pub(crate) const EXPECTED: &str = "expected Modal to answer by then";

pub(super) fn answer<T: DeserializeOwned>(
    call: &str,
    output: Output,
    expected: &str,
) -> Result<T, String> {
    match reply(call, output, expected) {
        Answer::Ok(value) => Ok(value),
        Answer::Error(why) | Answer::Unsent(why) => Err(why),
    }
}

fn reply<T: DeserializeOwned>(call: &str, output: Output, expected: &str) -> Answer<T> {
    let bytes = match output {
        Ok(bytes) => bytes,
        Err(failure) => {
            let failed = match failure.cause {
                Cause::TimedOut => format!("{}: {expected}", failure.message),
                Cause::Expired | Cause::Unstarted | Cause::Unwatched | Cause::Exited { .. } => {
                    failure.message
                }
            };
            return Answer::Error(format!("the Modal helper's `{call}`: {failed}"));
        }
    };
    match serde_json::from_slice::<Answer<T>>(&bytes) {
        Ok(Answer::Error(reported)) => Answer::Error(format!(
            "Modal refused the helper's `{call}`: {}: fix what Modal reports",
            reported.trim_end_matches('.')
        )),
        Ok(answer) => answer,
        Err(error) => Answer::Error(format!(
            "the Modal helper's `{call}` printed an invalid reply: {error}"
        )),
    }
}
