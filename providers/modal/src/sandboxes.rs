//! A role's sandbox on Modal, as `Modal`'s implementation of `Provider` publishes what it runs,
//! creates it, lists, reads and deletes it.
//!
//! Every run's sandboxes are in Pumpkin's one App, each tagged with its run, by which its run's
//! list finds it, and which every call on a sandbox that names one checks. Its `sandboxd`,
//! attached from this host, is started as root by Modal's own first process there, `dumb-init`,
//! and becomes the role's user before it serves (`--user`), listening behind Modal's TLS
//! tunnel, which takes connections from the settings' `dials_from` address alone. Modal blocks
//! external connections and public DNS lookups from `main`. The sandbox runs under gVisor with
//! its class's GPU, if any, and its role's CPU and memory as both its request and its limit.
//! Its timeout is the time left when the helper calls the SDK.
//!
//! A runner's companions are the sandbox's sidecars, which share its CPU, memory, tag and end.
//! A sidecar has no tunnel. Its separate network policy blocks external connections but can
//! allow public DNS lookups. The sandbox's containers reach one another by name.

use std::collections::BTreeMap;
use std::time::Duration;

use provider::command::{self, List, Pending, Service};
use provider::operation::Time;
use provider::{Console, Create, ListenDials, Listened, RunTag, SandboxId, Undeleted};
use schema::ir::Name;
use serde::Deserialize;

use crate::helper::{ASK_TIMEOUT, Helper, Id, Request};
use crate::{Commands, create};

/// How long a delete may run before it is killed: Modal stops a sandbox in seconds, and the
/// helper waits for each of the delete's in turn.
const DELETE_TIMEOUT: Duration = Duration::from_mins(10);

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
        let seconds = create.hard_end.since(time.unix).as_secs();
        if !(1..=86_400).contains(&seconds) {
            return Err(format!(
                "the sandbox has {seconds} whole seconds until its hard end: Modal requires 1 to 86,400"
            ));
        }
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
        let setup = crate::helper::Role {
            setup: request.setup,
            began: time.machine,
            relayed,
        };
        Ok(self.helper.start(
            &Request::Create(&request.create),
            time.machine,
            by,
            by,
            setup,
        ))
    }
}

impl command::Operations for Helper {
    fn locate(&self, run: &RunTag, name: &Name) -> Pending<'_, Result<SandboxId, String>> {
        self.locating(run, name)
    }

    fn list(&self, run: &RunTag, which: List<'_>) -> Pending<'_, Result<Vec<SandboxId>, String>> {
        let run = run.as_str();
        let request = match which {
            List::Inventory => Request::List { run },
            List::Ended(ids) => Request::Ended {
                run,
                ids: ids.iter().map(SandboxId::as_str).collect(),
            },
        };
        self.pending(&request, ASK_TIMEOUT, |answer: Result<Vec<Id>, String>| {
            answer.map(|ids| ids.into_iter().map(|id| id.0).collect())
        })
    }

    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Pending<'_, Result<(), Undeleted>> {
        let ids = ids.iter().filter(|id| Id::accepts(id.as_str()));
        let requested: Vec<_> = ids.clone().cloned().collect();
        if requested.is_empty() {
            return command::ready(Ok(()));
        }
        let request = Request::Delete {
            run: run.as_str(),
            ids: ids.map(SandboxId::as_str).collect(),
        };
        self.pending(&request, DELETE_TIMEOUT, move |answer| {
            deleted(requested, answer)
        })
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Pending<'_, Result<Console, String>> {
        if !Id::accepts(id.as_str()) {
            return command::ready(Err(format!(
                "`{}` is not a Modal sandbox's id: expected one of run {}'s",
                id.as_str(),
                run.as_str()
            )));
        }
        let request = Request::Console {
            run: run.as_str(),
            id: id.as_str(),
        };
        self.pending(&request, ASK_TIMEOUT, |answer| {
            answer.map(|text| Console { text })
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
