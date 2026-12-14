//! The helper, `pumpkin-modal.py`, through which the provider makes each call on Modal: a Python
//! program on Modal's SDK, which `uv` runs once for each call, with the packages that the lock
//! beside it pins (`uv run --frozen --script`), so that every call runs the same SDK.
//!
//! A call's [`Request`] goes to the helper's standard input as JSON, and its answer comes on its
//! standard output, `{"ok": …}` or `{"error": "…"}`, which is what Modal reported. Each call is
//! killed if it hasn't ended by the deadline its caller gives.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use provider::command::{self, Cause, Command, Job, Output, Pending, Step};
use provider::{RunTag, SandboxId};
use schema::ir::Name;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
#[cfg(all(target_os = "linux", feature = "live"))]
use stdx::{Context as _, Deadline};

use crate::create;

// `HOME` is where Modal's own configuration lies, and `PATH` where `uv` is. No variable of Modal's
// or of `uv`'s, such as `MODAL_TOKEN_ID` or `UV_INDEX`, steers the helper to another workspace or
// to other packages.
const CALL_ENVIRONMENT: &[&str] = &["HOME", "PATH"];

// A call that `uv` runs from its cache starts in about a second, and Modal answers it at once;
// `uv` may first download the lock's packages and an interpreter, which takes seconds more, and
// Modal's SDK retries a lost connection for about a minute, so past two a call is hung:
// https://github.com/modal-labs/modal-client/blob/dbb24aba92e2c6c4fa8a123234813cfa48e09b0b/py/modal/_utils/grpc_utils.py#L427-L428
pub(crate) const ASK_TIMEOUT: Duration = Duration::from_mins(2);

pub(super) const ID_PREFIX: &str = "sb-";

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
    /// Reaches the workspace that the profile names.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Ready,
    /// Imports the image at each of `references`, a reference by digest, using the named Modal
    /// secret when given. With `sandboxd`, it builds that into each. Answers their ids, in the
    /// order of `references`.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Import {
        references: Vec<&'a str>,
        secret: Option<&'a str>,
        sandboxd: Option<create::Sandboxd<'a>>,
    },
    /// Creates a sandbox, and answers its id, its tunnels and the phases of the create that it
    /// timed.
    Create(&'a create::Request<'a>),
    /// IDs matching both tags used at launch. The name is only unique within the run.
    Locate { run: &'a str, name: &'a str },
    /// Fills an image with an asset's files, and answers its id.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Fill(&'a crate::assets::Fill<'a>),
    /// Whether Modal holds the image whose id is `image`: false once it is deleted.
    #[cfg(all(target_os = "linux", feature = "live"))]
    Held { image: &'a str },
    /// The sandboxes of `run` that haven't finished, each with whether it has ended.
    List { run: &'a str },
    /// Terminates each of `run`'s sandboxes that `ids` name, and answers why each that failed did.
    Delete { run: &'a str, ids: Vec<&'a str> },
    /// The end of what sandbox `id` of `run` has printed.
    Console { run: &'a str, id: &'a str },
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
pub(crate) struct Helper {
    script: PathBuf,
    dir: PathBuf,
    profile: Profile,
    config: Option<ConfigFile>,
}

impl Helper {
    pub(crate) fn new(
        script: &Path,
        dir: &Path,
        profile: Profile,
        config: Option<ConfigFile>,
    ) -> Self {
        Self {
            script: script.to_owned(),
            dir: dir.to_owned(),
            profile,
            config,
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(crate) fn prepare(&self) -> Result<(), String> {
        // Python's tempfile silently falls back to another directory if TMPDIR is missing.
        let temp = self.dir.join("tmp");
        std::fs::create_dir_all(&temp).context(temp.display())
    }

    fn command(&self, input: Vec<u8>, by: Duration) -> Command {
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
        let mut arguments = ["run", "--frozen", "--quiet", "--no-config", "--script"]
            .map(OsString::from)
            .to_vec();
        arguments.push(self.script.clone().into_os_string());
        Command {
            program: "uv",
            arguments,
            retain_env: CALL_ENVIRONMENT,
            env,
            input: Some(input),
            by,
        }
    }

    #[cfg(all(target_os = "linux", feature = "live"))]
    pub(crate) fn call<T: DeserializeOwned>(
        &self,
        request: &Request<'_>,
        by: Deadline,
        expected: &str,
    ) -> Result<T, String> {
        let input = request.encode();
        let command = self.command(input, by.remaining().unwrap_or_default());
        answer(
            request.name(),
            command::execute(&command, Duration::ZERO),
            expected,
        )
    }

    pub(crate) fn pending<T: DeserializeOwned, U: 'static>(
        &self,
        request: &Request<'_>,
        by: Limit,
        finish: impl FnOnce(Result<T, String>) -> Completed<U> + 'static,
    ) -> Pending<'_, U> {
        let call = request.name();
        Box::new(Call::Send {
            helper: self,
            input: request.encode(),
            by,
            finish: Box::new(move |output| finish(answer(call, output, EXPECTED))),
        })
    }

    pub(super) fn locating(
        &self,
        run: &RunTag,
        name: &Name,
    ) -> Pending<'_, Result<SandboxId, String>> {
        Box::new(Locate {
            helper: self,
            run: run.clone(),
            name: name.clone(),
            by: None,
        })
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
            Self::Locate { .. } => "locate",
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Fill(_) => "fill",
            #[cfg(all(target_os = "linux", feature = "live"))]
            Self::Held { .. } => "held",
            Self::List { .. } => "list",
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

struct Locate<'h> {
    helper: &'h Helper,
    run: RunTag,
    name: Name,
    by: Option<Duration>,
}

impl Job<Result<SandboxId, String>> for Locate<'_> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<Result<SandboxId, String>> {
        let by = *self
            .by
            .get_or_insert_with(|| now.saturating_add(Duration::from_secs(30)));
        let run = self.run.as_str();
        let name = self.name.as_str();
        if now >= by {
            return Step::Done(Err(format!(
                "Modal has not confirmed sandbox `{name}` for run `{run}`"
            )));
        }
        let request = Request::Locate { run, name };
        let Some(output) = output else {
            return Step::Run(self.helper.command(request.encode(), by));
        };
        let ids = match answer::<Vec<String>>(request.name(), output, EXPECTED) {
            Ok(ids) => ids,
            Err(why) => return Step::Done(Err(why)),
        };
        // The launch can become visible after a negative lookup.
        match ids.as_slice() {
            [] => Step::Sleep(by.min(now.saturating_add(Duration::from_secs(2)))),
            [id] if id.starts_with(ID_PREFIX) && id != ID_PREFIX => {
                Step::Done(Ok(SandboxId::from(id.clone())))
            }
            [_] => Step::Done(Err("Modal returned an invalid sandbox ID".into())),
            _ => Step::Done(Err(format!(
                "Modal lists multiple sandboxes named `{name}` for run `{run}`"
            ))),
        }
    }
}

pub(crate) const EXPECTED: &str = "expected Modal to answer by then";

fn answer<T: DeserializeOwned>(call: &str, output: Output, expected: &str) -> Result<T, String> {
    let bytes = output.map_err(|failure| {
        let failed = match failure.cause {
            Cause::TimedOut => format!("{}: {expected}", failure.message),
            Cause::Expired | Cause::Unstarted | Cause::Unwatched | Cause::Exited { .. } => {
                failure.message
            }
        };
        format!("the Modal helper's `{call}`: {failed}")
    })?;
    match serde_json::from_slice::<Answer<T>>(&bytes) {
        Ok(Answer::Ok(answer)) => Ok(answer),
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

pub(crate) enum Limit {
    By(Duration),
    Within(Duration),
}

pub(crate) enum Completed<T> {
    Claim(SandboxId, T),
    Done(T),
}

type Finish<T> = Box<dyn FnOnce(Output) -> Completed<T>>;

enum Call<'h, T> {
    Send {
        helper: &'h Helper,
        input: Vec<u8>,
        by: Limit,
        finish: Finish<T>,
    },
    Await(Finish<T>),
    Return(T),
    Finished,
}

pub(crate) fn ready<T: 'static>(result: T) -> Pending<'static, T> {
    Box::new(Call::Return(result))
}

impl<T> Job<T> for Call<'_, T> {
    fn step(&mut self, now: Duration, output: Option<Output>) -> Step<T> {
        match (std::mem::replace(self, Self::Finished), output) {
            (
                Self::Send {
                    helper,
                    input,
                    by,
                    finish,
                },
                None,
            ) => {
                let by = match by {
                    Limit::By(by) => by,
                    Limit::Within(timeout) => now.saturating_add(timeout),
                };
                *self = Self::Await(finish);
                Step::Run(helper.command(input, by))
            }
            (Self::Await(finish), Some(output)) => match finish(output) {
                Completed::Claim(id, result) => {
                    *self = Self::Return(result);
                    Step::Claim(command::Allocation::Known(id))
                }
                Completed::Done(result) => Step::Done(result),
            },
            (Self::Return(result), None) => Step::Done(result),
            _ => unreachable!("only a pending Modal command takes one response"),
        }
    }
}
