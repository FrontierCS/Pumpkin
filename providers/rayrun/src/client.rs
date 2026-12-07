//! The rayrun API as the provider calls it: JSON requests bounded by their timeouts, with the
//! sandboxes a run's tag names, and what a sandbox printed.

use std::collections::BTreeMap;
use std::fs::File;
use std::thread;
use std::time::{Duration, Instant};

use provider::{Console, Listed, PublishError, RunTag, SandboxId, Sweep, Undeleted};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use stdx::Deadline;
use ureq::http::StatusCode;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

use crate::RUN_LABEL;

/// How long connecting to the API may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a call that is not part of a create may wait on the API.
const CALL_TIMEOUT: Duration = Duration::from_mins(1);

/// How long an image import may run before the provider gives up and cancels it.
const IMPORT_TIMEOUT: Duration = Duration::from_hours(2);

/// How long between two looks at an image import.
const IMPORT_POLL: Duration = Duration::from_secs(1);

/// The most characters of an error's body that a message quotes.
const MAX_ERROR_CHARS: usize = 512;

/// A rayrun API reached, with the token every call presents.
pub(crate) struct Client {
    agent: ureq::Agent,
    base: String,
    token: String,
}

impl Client {
    /// The API at `base`, such as `https://api.rayrunos.com/v1`, whose calls present `token`,
    /// and whose TLS trusts `ca`, a DER certificate, or Web PKI's roots if none.
    pub(crate) fn new(base: &str, token: String, ca: Option<Vec<u8>>) -> Self {
        let roots = match ca {
            Some(ca) => {
                let ca = Certificate::from_der(&ca).to_owned();
                RootCerts::new_with_certs(&[ca])
            }
            None => RootCerts::WebPki,
        };
        let agent = ureq::Agent::config_builder()
            // The API's own error reaches the caller as the API gave it.
            .http_status_as_error(false)
            // The API's base names its endpoint: a redirect reaches the caller as it is.
            .max_redirects(0)
            // The token goes to the API alone, not through a proxy that the environment names.
            .proxy(None)
            .tls_config(TlsConfig::builder().root_certs(roots).build())
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_per_read(Some(CALL_TIMEOUT))
            .timeout_per_write(Some(CALL_TIMEOUT))
            .build()
            .into();
        Self {
            agent,
            base: base.trim_end_matches('/').to_owned(),
            token,
        }
    }

    /// Checks that the API answers, and that the token reaches an account.
    pub(crate) fn check(&self) -> Result<(), String> {
        let _: Value = self.get_json("/auth/me")?;
        Ok(())
    }

    /// What sandboxes of `run` the API lists, omitting those it has terminated, which rayrun
    /// keeps only as records. Each is marked with whether it has ended.
    pub(crate) fn listed(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        let path = format!("/sandboxes?label={RUN_LABEL}={}", run.as_str());
        let page: SandboxPage = self.get_json(&path)?;
        let listed = (page.sandboxes.into_iter())
            .filter(|sandbox| sandbox.status != "Terminated")
            .map(|sandbox| Listed {
                id: SandboxId::from(sandbox.id),
                ended: !matches!(sandbox.status.as_str(), "Running" | "Creating"),
            });
        Ok(listed.collect())
    }

    /// Sandbox `id`, or `None` if the API knows none by it.
    pub(crate) fn sandbox(&self, id: &SandboxId) -> Result<Option<Sandbox>, String> {
        let path = format!("/sandboxes/{}", id.as_str());
        let (status, body) = self.get(&path)?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let sandbox = Self::json("GET", &path, status, &body)?;
        Ok(Some(sandbox))
    }

    /// Deletes sandbox `id`. An id that names no sandbox counts as deleted.
    pub(crate) fn delete_sandbox(&self, id: &SandboxId) -> Result<(), String> {
        let path = format!("/sandboxes/{}", id.as_str());
        let (status, body) = self.delete(&path)?;
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(refusal("DELETE", &path, status, &body))
        }
    }

    /// What sandbox `id` printed, for diagnostics alone.
    pub(crate) fn log(&self, id: &SandboxId) -> Result<String, String> {
        let path = format!("/sandboxes/{}/log", id.as_str());
        let (status, body) = self.get(&path)?;
        Self::text("GET", &path, status, &body)
    }

    pub(crate) fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        let Some(sandbox) = self.sandbox(id)? else {
            return Err(format!(
                "`{}` names no rayrun sandbox: name one that the run's list finds",
                id.as_str()
            ));
        };
        if sandbox.labels.get(RUN_LABEL).map(String::as_str) != Some(run.as_str()) {
            return Err(format!(
                "sandbox `{}` is not one of run {}'s: name one that the run's list finds",
                id.as_str(),
                run.as_str()
            ));
        }
        Ok(Console {
            text: self.log(id)?,
        })
    }

    fn get(&self, path: &str) -> Result<(StatusCode, String), String> {
        let url = self.url(path);
        let authorization = self.authorization();
        let call = self
            .agent
            .get(&url)
            .header("Authorization", authorization.as_str())
            .config()
            .timeout_global(Some(CALL_TIMEOUT))
            .build();
        let response = call
            .call()
            .map_err(|error| format!("`GET {path}` of rayrun failed: {error}"))?;
        read(response, "GET", path)
    }

    fn delete(&self, path: &str) -> Result<(StatusCode, String), String> {
        let url = self.url(path);
        let authorization = self.authorization();
        let call = self
            .agent
            .delete(&url)
            .header("Authorization", authorization.as_str())
            .config()
            .timeout_global(Some(CALL_TIMEOUT))
            .build();
        let response = call
            .call()
            .map_err(|error| format!("`DELETE {path}` of rayrun failed: {error}"))?;
        read(response, "DELETE", path)
    }

    /// Imports `file`, a Docker archive of `digest`, as the image `name`, and returns rayrun's
    /// reference to it. Cancels the import and returns [`PublishError::Interrupted`] once
    /// `interrupted` says so.
    pub(crate) fn import(
        &self,
        name: &str,
        digest: &str,
        attach_port: u16,
        file: File,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<String, PublishError> {
        let headers = [
            ("X-Rayrun-Image-Name", name.to_owned()),
            ("X-Rayrun-Image-Digest", digest.to_owned()),
            ("X-Rayrun-Attach-Port", attach_port.to_string()),
        ];
        let (status, body) = self
            .post_file("/images/import", &headers, file)
            .map_err(PublishError::Failed)?;
        let import: Import =
            Self::json("POST", "/images/import", status, &body).map_err(PublishError::Failed)?;
        if let Some(reference) = import.image_ref {
            return Ok(reference);
        }
        let id = import.id.ok_or_else(|| {
            PublishError::Failed(
                "rayrun accepted the import but named no import id: try again".to_owned(),
            )
        })?;
        let started = Instant::now();
        loop {
            if interrupted() {
                let _ = self.cancel_import(&id);
                return Err(PublishError::Interrupted);
            }
            if started.elapsed() >= IMPORT_TIMEOUT {
                let _ = self.cancel_import(&id);
                return Err(PublishError::Failed(format!(
                    "rayrun didn't import `{name}` within {IMPORT_TIMEOUT:?}: cancel it and try \
                     again"
                )));
            }
            thread::sleep(IMPORT_POLL);
            let path = format!("/images/imports/{id}");
            let (status, body) = self.get(&path).map_err(PublishError::Failed)?;
            let import: Import =
                Self::json("GET", &path, status, &body).map_err(PublishError::Failed)?;
            match import.status.as_str() {
                "succeeded" => {
                    return import.image_ref.ok_or_else(|| {
                        PublishError::Failed(format!(
                            "rayrun imported `{name}` but named no image: try again"
                        ))
                    });
                }
                "failed" | "cancelled" => {
                    let log = self.import_log(&id).unwrap_or_default();
                    let log: String = log.chars().take(MAX_ERROR_CHARS).collect();
                    let why = import
                        .error
                        .or(import.message)
                        .unwrap_or_else(|| format!("ended `{}`", import.status));
                    return Err(PublishError::Failed(format!(
                        "rayrun's import of `{name}` failed: {why}: {log}"
                    )));
                }
                "" => {
                    return Err(PublishError::Failed(format!(
                        "rayrun's import of `{name}` answered no status: try again"
                    )));
                }
                _ => {}
            }
        }
    }

    /// rayrun's reference to its image named `name`, if it holds one.
    pub(crate) fn image_named(&self, name: &str) -> Result<Option<String>, String> {
        let page: ImagesPage = self.get_json("/images")?;
        let named = (page.images.into_iter())
            .find(|image| image.name == name)
            .map(|image| image.reference);
        Ok(named)
    }

    fn import_log(&self, id: &str) -> Result<String, String> {
        let path = format!("/images/imports/{id}/log");
        let (status, body) = self.get(&path)?;
        Self::text("GET", &path, status, &body)
    }

    fn cancel_import(&self, id: &str) -> Result<(), String> {
        let path = format!("/images/imports/{id}");
        let (status, body) = self.delete(&path)?;
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(refusal("DELETE", &path, status, &body))
        }
    }

    fn post_file(
        &self,
        path: &str,
        headers: &[(&str, String)],
        file: File,
    ) -> Result<(StatusCode, String), String> {
        let url = self.url(path);
        let authorization = self.authorization();
        let mut call = self
            .agent
            .post(&url)
            .header("Authorization", authorization.as_str())
            .header("Content-Type", "application/octet-stream");
        for (name, value) in headers {
            call = call.header(*name, value.as_str());
        }
        let call = call.config().timeout_global(Some(IMPORT_TIMEOUT)).build();
        let response = call
            .send(file)
            .map_err(|error| format!("`POST {path}` of rayrun failed: {error}"))?;
        read(response, "POST", path)
    }

    pub(crate) fn create(
        &self,
        body: &Value,
        idempotency: &str,
        by: Deadline,
    ) -> Result<Sandbox, String> {
        let headers = [("Idempotency-Key", idempotency.to_owned())];
        let (status, body) = self.send_json("POST", "/sandboxes", body, &headers, by)?;
        Self::json("POST", "/sandboxes", status, &body)
    }

    pub(crate) fn put_file(
        &self,
        id: &SandboxId,
        path: &str,
        bytes: Vec<u8>,
        by: Deadline,
    ) -> Result<(), String> {
        let path = format!("/sandboxes/{}/files/{path}", id.as_str());
        let left = left(by, &format!("`PUT {path}` could be sent"))?;
        let url = self.url(&path);
        let authorization = self.authorization();
        let call = self
            .agent
            .put(&url)
            .header("Authorization", authorization.as_str())
            .header("Content-Type", "application/octet-stream")
            .config()
            .timeout_global(Some(left))
            .build();
        let response = call
            .send(bytes)
            .map_err(|error| format!("`PUT {path}` of rayrun failed: {error}"))?;
        let (status, body) = read(response, "PUT", &path)?;
        Self::text("PUT", &path, status, &body).map(drop)
    }

    /// Uploads `file` as `path`, a file's path below the sandbox's workdir, by `by`.
    pub(crate) fn put_file_path(
        &self,
        id: &SandboxId,
        path: &str,
        file: File,
        by: Deadline,
    ) -> Result<(), String> {
        let Some(left) = by.remaining() else {
            return Err(format!(
                "the deadline passed before `{path}` could be uploaded to sandbox `{}`",
                id.as_str()
            ));
        };
        let path = format!("/sandboxes/{}/files/{path}", id.as_str());
        let url = self.url(&path);
        let authorization = self.authorization();
        let call = self
            .agent
            .put(&url)
            .header("Authorization", authorization.as_str())
            .header("Content-Type", "application/octet-stream")
            .config()
            .timeout_global(Some(left))
            .build();
        let response = call
            .send(file)
            .map_err(|error| format!("`PUT {path}` of rayrun failed: {error}"))?;
        let (status, body) = read(response, "PUT", &path)?;
        Self::text("PUT", &path, status, &body).map(drop)
    }

    pub(crate) fn exec(&self, id: &SandboxId, command: &str, by: Deadline) -> Result<(), String> {
        let timeout = exec_timeout(by, command, id)?;
        let body = serde_json::json!({ "command": command, "timeout_seconds": timeout });
        self.exec_body(id, &body, command, timeout, by)
    }

    pub(crate) fn exec_argv(
        &self,
        id: &SandboxId,
        argv: &[String],
        by: Deadline,
    ) -> Result<(), String> {
        let shown = argv.join(" ");
        let timeout = exec_timeout(by, &shown, id)?;
        let body = serde_json::json!({ "argv": argv, "timeout_seconds": timeout });
        self.exec_body(id, &body, &shown, timeout, by)
    }

    fn exec_body(
        &self,
        id: &SandboxId,
        body: &Value,
        shown: &str,
        timeout: u64,
        by: Deadline,
    ) -> Result<(), String> {
        let path = format!("/sandboxes/{}/exec", id.as_str());
        let (status, body) = self.send_json("POST", &path, body, &[], by)?;
        let exec: Exec = Self::json("POST", &path, status, &body)?;
        if exec.timed_out {
            return Err(format!(
                "`{shown}` in sandbox `{}` timed out after {timeout} s: {}",
                id.as_str(),
                output(&exec)
            ));
        }
        match exec.exit_code {
            Some(0) => Ok(()),
            Some(code) => Err(format!(
                "`{shown}` in sandbox `{}` exited {code}: {}",
                id.as_str(),
                output(&exec)
            )),
            None => Err(format!(
                "`{shown}` in sandbox `{}` gave no exit status: {}",
                id.as_str(),
                output(&exec)
            )),
        }
    }

    pub(crate) fn put_runtime(
        &self,
        id: &SandboxId,
        name: &str,
        spec: &Value,
        by: Deadline,
    ) -> Result<(), String> {
        let path = format!("/sandboxes/{}/runtimes/{name}", id.as_str());
        let (status, body) = self.send_json("PUT", &path, spec, &[], by)?;
        if status.is_success() {
            Ok(())
        } else {
            Err(refusal("PUT", &path, status, &body))
        }
    }

    fn send_json(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        headers: &[(&str, String)],
        by: Deadline,
    ) -> Result<(StatusCode, String), String> {
        let left = left(by, &format!("`{method} {path}` could be sent"))?;
        let url = self.url(path);
        let authorization = self.authorization();
        let mut call = match method {
            "POST" => self.agent.post(&url),
            "PUT" => self.agent.put(&url),
            other => return Err(format!("`{other}` is no method this client sends")),
        };
        call = call
            .header("Authorization", authorization.as_str())
            .header("Content-Type", "application/json");
        for (name, value) in headers {
            call = call.header(*name, value.as_str());
        }
        let call = call.config().timeout_global(Some(left)).build();
        let bytes = serde_json::to_vec(body)
            .map_err(|error| format!("`{method} {path}`'s body can't be written: {error}"))?;
        let response = call
            .send(bytes)
            .map_err(|error| format!("`{method} {path}` of rayrun failed: {error}"))?;
        read(response, method, path)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        let (status, body) = self.get(path)?;
        Self::json("GET", path, status, &body)
    }

    fn json<T: DeserializeOwned>(
        method: &str,
        path: &str,
        status: StatusCode,
        body: &str,
    ) -> Result<T, String> {
        if !status.is_success() {
            return Err(refusal(method, path, status, body));
        }
        serde_json::from_str(body).map_err(|error| {
            format!(
                "`{method} {path}` of rayrun answered a body that is not the JSON expected: \
                 {error}"
            )
        })
    }

    fn text(method: &str, path: &str, status: StatusCode, body: &str) -> Result<String, String> {
        if status.is_success() {
            Ok(body.to_owned())
        } else {
            Err(refusal(method, path, status, body))
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn authorization(&self) -> String {
        format!("Bearer {}", self.token)
    }
}

impl Sweep for Client {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        let mut failed = Vec::new();
        for id in ids {
            match self.sandbox(id) {
                Ok(None) => {}
                Ok(Some(sandbox))
                    if sandbox.labels.get(RUN_LABEL).map(String::as_str) != Some(run.as_str()) =>
                {
                    failed.push((
                        id.clone(),
                        format!(
                            "sandbox `{}` isn't tagged as run {}'s: leave it",
                            id.as_str(),
                            run.as_str()
                        ),
                    ));
                }
                Ok(Some(_)) => {
                    if let Err(why) = self.delete_sandbox(id) {
                        failed.push((id.clone(), why));
                    }
                }
                Err(why) => failed.push((id.clone(), why)),
            }
        }
        Undeleted::of(failed)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        self.listed(run)
    }
}

/// The time left before `by`, or why `what` can't happen.
fn left(by: Deadline, what: &str) -> Result<Duration, String> {
    by.remaining()
        .ok_or_else(|| format!("the deadline passed before {what}"))
}

/// The seconds that `shown` may run in `id`: what is left of `by`, within the API's hour.
fn exec_timeout(by: Deadline, shown: &str, id: &SandboxId) -> Result<u64, String> {
    let left = by.remaining().ok_or_else(|| {
        format!(
            "the deadline passed before `{shown}` could run in sandbox `{}`",
            id.as_str()
        )
    })?;
    Ok(left.as_secs().clamp(1, 3600))
}

/// What a call answers, with the status its body came with.
fn read(
    mut response: ureq::http::Response<ureq::Body>,
    method: &str,
    path: &str,
) -> Result<(StatusCode, String), String> {
    let status = response.status();
    response
        .body_mut()
        .read_to_string()
        .map(|body| (status, body))
        .map_err(|error| format!("`{method} {path}` of rayrun answered no readable body: {error}"))
}

/// Why the API refused a call, as its error envelope states it, or its body.
fn refusal(method: &str, path: &str, status: StatusCode, body: &str) -> String {
    #[derive(Deserialize)]
    struct Envelope {
        error: String,
        #[serde(default)]
        message: Option<String>,
    }
    let said = match serde_json::from_str::<Envelope>(body) {
        Ok(Envelope { error, message }) => match message {
            Some(message) if !message.is_empty() => format!("{error}: {message}"),
            _ => error,
        },
        Err(_) => body.chars().take(MAX_ERROR_CHARS).collect(),
    };
    format!("rayrun refused `{method} {path}` with {status}: {said}")
}

#[derive(Deserialize)]
struct SandboxPage {
    sandboxes: Vec<Sandbox>,
}

#[derive(Deserialize)]
struct ImagesPage {
    images: Vec<ImageInfo>,
}

#[derive(Deserialize)]
struct ImageInfo {
    #[serde(rename = "ref")]
    reference: String,
    name: String,
}

#[derive(Deserialize)]
struct Exec {
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    truncated: bool,
}

fn output(exec: &Exec) -> String {
    let text = format!("stdout: {}; stderr: {}", exec.stdout, exec.stderr);
    let text: String = text.chars().take(MAX_ERROR_CHARS).collect();
    if exec.truncated {
        format!("{text} (truncated)")
    } else {
        text
    }
}

#[derive(Deserialize)]
struct Import {
    #[serde(default, rename = "import_id", alias = "id")]
    id: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    image_ref: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Sandbox {
    pub(crate) id: String,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) labels: BTreeMap<String, String>,
}
