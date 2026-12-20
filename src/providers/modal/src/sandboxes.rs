use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use provider::{
    Console, Create, Listed, ListenDials, Listened, RunTag, SandboxId, SandboxdRef, Sweep,
    Undeleted,
};
use serde::Deserialize;
use stdx::Deadline;
use stdx::time::{Clock as _, Machine};

use crate::create::{self, Made};
use crate::helper::{ASK_TIMEOUT, Request};
use crate::{Modal, Reached};

const DELETE_TIMEOUT: Duration = Duration::from_mins(10);

const ID_PREFIX: &str = "sb-";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Running {
    id: String,
    ended: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deleted {
    failed: BTreeMap<String, Undone>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Undone {
    Error(String),
    Refused(String),
}

pub(crate) fn publish_sandboxd(path: &Path) -> Result<SandboxdRef, String> {
    let Some(shown) = path.to_str().filter(|_| path.is_absolute()) else {
        return Err(format!(
            "the sandboxd {} isn't at an absolute path of UTF-8: give one, as Modal's SDK \
             attaches a file by such a path",
            path.display()
        ));
    };
    Ok(SandboxdRef::from(shown.to_owned()))
}

impl Modal {
    pub(crate) fn create_sandbox(
        &self,
        create: &Create,
        dials: &ListenDials,
    ) -> Result<Listened, String> {
        let began = Machine.now();
        let Some(class) = self.classes.get(&create.class) else {
            return Err(format!(
                "the provider has no class `{}`: expected one of those it declared",
                create.class
            ));
        };
        let gpu = class.gpu.as_ref().map(|gpu| gpu.name.written.as_str());
        let request = Request::Create(create::request(create, dials, gpu, self.dials_from)?);
        let made = self
            .reached
            .helper
            .call::<Made>(&request, Deadline::at_unix(create.by.since_epoch()));
        let made = made.map_err(|error| {
            format!("{error}; what Modal made by then, if anything, the run's list finds")
        })?;
        (made.listened(began, !dials.companions.is_empty()))
            .map_err(|error| format!("{error}; the run's list finds the sandbox"))
    }

    pub(crate) fn read_console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        if !id.as_str().starts_with(ID_PREFIX) {
            return Err(format!(
                "`{}` is not a Modal sandbox's id: expected one of run {}'s",
                id.as_str(),
                run.as_str()
            ));
        }
        let request = Request::Console {
            run: run.as_str(),
            id: id.as_str(),
        };
        let text = self
            .reached
            .helper
            .call::<String>(&request, Deadline::after(ASK_TIMEOUT))?;
        Ok(Console { text })
    }
}

impl Sweep for Reached {
    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        let request = Request::List { run: run.as_str() };
        let running = (self.helper).call::<Vec<Running>>(&request, Deadline::after(ASK_TIMEOUT))?;
        let listed = (running.into_iter()).map(|Running { id, ended }| Listed {
            id: SandboxId::from(id),
            ended,
        });
        Ok(listed.collect())
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        let ids: Vec<&SandboxId> = (ids.iter())
            .filter(|id| id.as_str().starts_with(ID_PREFIX))
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let request = Request::Delete {
            run: run.as_str(),
            ids: ids.iter().map(|id| id.as_str()).collect(),
        };
        let called = self.helper.call(&request, Deadline::after(DELETE_TIMEOUT));
        let Deleted { failed } = match called {
            Ok(deleted) => deleted,
            Err(why) => {
                let failed = ids.into_iter().map(|id| (id.clone(), why.clone()));
                return Undeleted::of(failed.collect());
            }
        };
        let failed = (failed.into_iter()).map(|(id, undone)| {
            let why = match undone {
                Undone::Error(why) => {
                    format!(
                        "Modal failed to delete sandbox {id}: {}: fix what Modal reports",
                        why.trim_end_matches('.')
                    )
                }
                Undone::Refused(why) => why,
            };
            (SandboxId::from(id), why)
        });
        Undeleted::of(failed.collect())
    }
}
