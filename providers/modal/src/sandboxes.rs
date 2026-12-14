//! A role's sandbox on Modal, as `Modal`'s implementation of `Provider` publishes what it runs,
//! creates it, lists, reads and deletes it.
//!
//! Every run's sandboxes are in Pumpkin's one App, each tagged with its run, by which its run's
//! list finds it, and which every call on a sandbox that names one checks. Its `sandboxd`,
//! attached from this host, is started as root by Modal's own first process there, `dumb-init`,
//! and becomes the role's user before it serves (`--user`), listening behind Modal's TLS
//! tunnel, which takes connections from the settings' `dials_from` address alone. The sandbox has
//! no connection out, though Modal's resolver still answers its DNS queries; it runs under gVisor
//! with its class's GPU, if any, and its role's CPU and memory as both its request and its limit;
//! and Modal ends it at its hard end, if nothing ends it first.
//!
//! A runner's companions are the sandbox's sidecars, which share its CPU, memory, tag and end.
//! A sidecar has no tunnel and no connection out. The sandbox's containers reach one another by
//! name, and nothing separates them.

use std::collections::BTreeMap;
use std::time::Duration;

use provider::command::{self, Pending, Service};
use provider::operation::Time;
use provider::{Console, Create, Listed, ListenDials, Listened, RunTag, SandboxId, Undeleted};
use schema::ir::Name;
use serde::Deserialize;

use crate::Commands;
use crate::create::{self, Made};
use crate::helper::{self, ASK_TIMEOUT, Completed, Helper, ID_PREFIX, Limit, Request};

/// How long a delete may run before it is killed: Modal stops a sandbox in seconds, and the
/// helper waits for each of the delete's in turn.
const DELETE_TIMEOUT: Duration = Duration::from_mins(10);

/// What the helper's `list` returns of a sandbox.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Running {
    id: String,
    ended: bool,
}

/// What the helper's `delete` returns: why each sandbox that it failed to delete failed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deleted {
    failed: BTreeMap<String, String>,
}

impl Service<ListenDials, Listened> for Commands {
    fn operations(&self) -> &dyn command::Operations {
        &self.helper
    }

    fn start(
        &self,
        create: &Create,
        dials: ListenDials,
        time: Time,
    ) -> Result<Pending<'_, Result<Listened, String>>, String> {
        let Some(class) = self.classes.get(&create.class) else {
            return Err(format!(
                "the provider has no class `{}`: expected one of those it declared",
                create.class
            ));
        };
        let gpu = class.gpu.as_ref().map(|gpu| gpu.written.as_str());
        let request = create::request(create, &dials, gpu, self.dials_from)?;
        let relayed = !dials.companions.is_empty();
        let by = time.create_by(create);
        Ok(self.helper.pending(
            &Request::Create(&request),
            Limit::By(by),
            move |answer: Result<Made, String>| {
                match answer {
                    Err(error) => Completed::Done(Err(format!(
                        "{error}; what Modal made by then, if anything, the run's list finds"
                    ))),
                    Ok(made) => {
                        // Modal assigns the ID. A bad tunnel still leaves a sandbox to delete.
                        let id = SandboxId::from(made.id.clone());
                        let result = made
                            .listened(time.machine, relayed)
                            .map_err(|error| format!("{error}; the run's list finds the sandbox"));
                        Completed::Claim(id, result)
                    }
                }
            },
        ))
    }
}

impl command::Operations for Helper {
    fn locate(&self, run: &RunTag, name: &Name) -> Pending<'_, Result<SandboxId, String>> {
        self.locating(run, name)
    }

    fn list(&self, run: &RunTag) -> Pending<'_, Result<Vec<Listed>, String>> {
        let request = Request::List { run: run.as_str() };
        self.pending(
            &request,
            Limit::Within(ASK_TIMEOUT),
            |answer: Result<Vec<Running>, String>| {
                Completed::Done(answer.map(|running| {
                    running
                        .into_iter()
                        .map(|Running { id, ended }| Listed {
                            id: SandboxId::from(id),
                            ended,
                        })
                        .collect()
                }))
            },
        )
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Pending<'_, Result<(), Undeleted>> {
        let ids = ids.iter().filter(|id| id.as_str().starts_with(ID_PREFIX));
        let requested: Vec<_> = ids.clone().cloned().collect();
        if requested.is_empty() {
            return helper::ready(Ok(()));
        }
        let request = Request::Delete {
            run: run.as_str(),
            ids: ids.map(SandboxId::as_str).collect(),
        };
        self.pending(&request, Limit::Within(DELETE_TIMEOUT), move |answer| {
            Completed::Done(deleted(requested, answer))
        })
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Pending<'_, Result<Console, String>> {
        if !id.as_str().starts_with(ID_PREFIX) {
            return helper::ready(Err(format!(
                "`{}` is not a Modal sandbox's id: expected one of run {}'s",
                id.as_str(),
                run.as_str()
            )));
        }
        let request = Request::Console {
            run: run.as_str(),
            id: id.as_str(),
        };
        self.pending(&request, Limit::Within(ASK_TIMEOUT), |answer| {
            Completed::Done(answer.map(|text| Console { text }))
        })
    }
}

fn deleted(ids: Vec<SandboxId>, answer: Result<Deleted, String>) -> Result<(), Undeleted> {
    let Deleted { failed } = match answer {
        Ok(deleted) => deleted,
        Err(why) => {
            let failed = ids.into_iter().map(|id| (id, why.clone()));
            return Undeleted::of(failed.collect());
        }
    };
    let mut failed: Vec<_> = failed
        .into_iter()
        .map(|(id, why)| {
            let why = format!("Modal failed to delete sandbox {id}: {why}");
            (SandboxId::from(id), why)
        })
        .collect();
    if let Some((_, why)) = failed.last_mut() {
        why.push_str(": fix what Modal reports");
    }
    Undeleted::of(failed)
}
