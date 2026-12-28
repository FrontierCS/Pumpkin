use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read as _;
use std::process::{Child, ExitStatus, Stdio};

use process::Environment;
use provider::RunTag;
use runtime::Record;
use serde_json::{Value, json};
use stdx::Context as _;
use tempfile::TempDir;
use voice::next;
use workspace::Workspace;

use super::http::{Response, Status};

const SAID_MAX_BYTES: u64 = 64 * 1024;

pub enum Offer {
    Stop,
    CleanUp,
}

impl Offer {
    pub fn of(record: &Record, live: bool) -> Option<Self> {
        if live {
            return Some(Self::Stop);
        }
        (!runtime::left_nothing(record.dir())).then_some(Self::CleanUp)
    }

    pub fn json(&self, id: &str, at: &next::At) -> Value {
        let (name, asks) = match self {
            Self::Stop => (
                "Cancel run",
                format!(
                    "Cancel run {id}? It stops the run, waits until it has ended, and removes \
                     what it left. This can't be undone."
                ),
            ),
            Self::CleanUp => (
                "Clean up",
                format!(
                    "Clean up after run {id}? It removes the sandboxes that the run left, and \
                     records a lost run as failed."
                ),
            ),
        };
        let command = next::of_run("cancel", at, &next::quoted(id));
        json!({ "name": name, "asks": asks, "command": command })
    }
}

#[derive(Default)]
pub struct Cancels {
    by_run: BTreeMap<String, Cancel>,
}

struct Cancel {
    child: Child,
    ended: Option<ExitStatus>,
    said: Said,
}

enum Said {
    Saying(TempDir),
    Said(String),
}

const SAID: &str = "said";

impl Cancels {
    pub fn start(&mut self, id: &RunTag, at: &next::At) -> Response {
        let under_way = match self.by_run.get_mut(id.as_str()) {
            Some(cancel) => cancel.reaped().map(|ended| ended.is_none()),
            None => Ok(false),
        };
        match under_way {
            Ok(true) => {
                return Response::refused(
                    Status::Conflict,
                    &format!(
                        "the page's cancel of run {0} goes on: read what it says: GET \
                         /api/runs/{0}/cancelling",
                        id.as_str()
                    ),
                );
            }
            Ok(false) => {}
            Err(error) => return Response::refused(Status::InternalServerError, &error),
        }
        match self.started(id, at) {
            Ok(cancel) => cancel.response().with_status(Status::Accepted),
            Err(error) => Response::refused(Status::InternalServerError, &error),
        }
    }

    pub fn said(&mut self, id: &RunTag) -> Response {
        let Some(cancel) = self.by_run.get_mut(id.as_str()) else {
            return Response::refused(
                Status::NotFound,
                &format!(
                    "the page started no cancel of run {0}: cancel it from the page, by POST \
                     /api/runs/{0}/cancel",
                    id.as_str()
                ),
            );
        };
        cancel.response()
    }

    fn started(&mut self, id: &RunTag, at: &next::At) -> Result<&mut Cancel, String> {
        let scratch = Workspace::find()?.scratch("pumpkin-")?;
        let path = scratch.path().join(SAID);
        let said = File::create(&path).context(path.display())?;
        let also = said.try_clone().context(path.display())?;
        let exe = workspace::exe("expected it to run `pumpkin cancel`")?;
        let mut command = process::command(exe, Environment::Inherited);
        command.arg("cancel");
        command.args(at.flags());
        command.arg(id.as_str());
        let child = process::spawn(&mut command, Stdio::null(), said.into(), also.into())?;
        let cancel = Cancel {
            child,
            ended: None,
            said: Said::Saying(scratch),
        };
        Ok(self
            .by_run
            .entry(id.as_str().to_owned())
            .insert_entry(cancel)
            .into_mut())
    }
}

impl Cancel {
    fn response(&mut self) -> Response {
        let said = self.reaped().and_then(|ended| {
            Ok(json!({
                "said": self.said(ended.is_some())?,
                "ended": ended.is_some(),
                "exit": ended.and_then(|status| status.code()),
            }))
        });
        match said {
            Ok(said) => Response::json(&said),
            Err(error) => Response::refused(Status::InternalServerError, &error),
        }
    }

    fn reaped(&mut self) -> Result<Option<ExitStatus>, String> {
        if self.ended.is_none() {
            let waited = self.child.try_wait();
            self.ended = waited.context("waiting for `pumpkin cancel` failed")?;
        }
        Ok(self.ended)
    }

    fn said(&mut self, ended: bool) -> Result<String, String> {
        let scratch = match &self.said {
            Said::Said(said) => return Ok(said.clone()),
            Said::Saying(scratch) => scratch,
        };
        let path = scratch.path().join(SAID);
        let file = File::open(&path).context(path.display())?;
        let mut said = Vec::new();
        (file.take(SAID_MAX_BYTES))
            .read_to_end(&mut said)
            .context(path.display())?;
        let said = String::from_utf8_lossy_owned(said);
        if ended
            && let Said::Saying(scratch) =
                std::mem::replace(&mut self.said, Said::Said(said.clone()))
        {
            let dir = scratch.path().display().to_string();
            scratch.close().context(dir)?;
        }
        Ok(said)
    }
}
