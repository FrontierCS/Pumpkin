use std::collections::BTreeMap;
use std::path::Path;

use carrier::attested::Listener;
use carrier::socket::Sockets;
use carrier::tunnel::Dialer;
use placement::{ByProvider, Placed};
use provider::{Assets, ImageRef, Meeting, Provider, RunTag, SandboxId, SandboxdRef, Undeleted};
use schema::ir::{Asset, Name};
use schema::workflow::{At, ByRole, ParseError, ParseErrors, RoleId, RunnerId, Workflow};
use stdx::Context;
use stdx::time::{Clock as _, Machine};

use super::{Deleted, Launches, Which, assets, provider_role};
use crate::execution::cleanup::Receipts;
use crate::record::claim::{Claim, Disk, Journal, Ownership};
use crate::{Host, Stopped, interruption, log, record};

#[path = "create.rs"]
mod create;
#[path = "meets.rs"]
mod meets;
pub(crate) use meets::Connection;
use meets::{Listening, listening};

use super::tunnel::WithCompanions;

type Holding<'p> = BTreeMap<RoleId, &'p dyn Assets>;

pub(crate) struct Capable<'p> {
    listening: Listening<'p>,
    holding: Holding<'p>,
}

/// Refuses the workflow if `placed` could never run on `providers`, whatever other runs use. It
/// reserves nothing. `providers` has each provider that `placed` names.
///
/// The inner error lists each refusal at its place in the IR. The outer error is a refusal with no
/// place in the IR, such as a provider whose class offers what the provider can't give.
// A request that no resources could ever satisfy is refused as it is made, as Slurm fails a job
// whose request has a fundamental flaw:
// https://github.com/SchedMD/slurm/blob/4e8cf4192ade61024f04a1d466d4f97456d178bf/src/slurmctld/job_mgr.c#L5588-L5599
pub fn fits(
    placed: &Placed,
    providers: &ByProvider<&dyn Provider>,
) -> Result<Result<(), ParseErrors>, String> {
    let Capable { holding, .. } = capable(placed, providers)?;
    let refused = unheld(placed, &holding);
    Ok(crate::task::capacity(
        placed,
        providers,
        refused,
        |provider, phases| provider.fits(phases),
    ))
}

pub(crate) fn capable<'p>(
    placed: &Placed,
    providers: &ByProvider<&'p dyn Provider>,
) -> Result<Capable<'p>, String> {
    let listening = listening(placed, providers)?;
    let holding = assets::publishers(placed, |role| {
        let provider = *providers.get(&placed.placement(role).provider);
        provider.assets()
    })
    .collect::<Result<_, _>>()?;
    Ok(Capable { listening, holding })
}

fn unheld(placed: &Placed, holding: &Holding<'_>) -> Vec<ParseError> {
    let workflow = placed.workflow();
    let mut unheld = Vec::new();
    for (&role, &assets) in holding {
        let sandbox = workflow.sandbox(role);
        let on = &placed.placement(role).provider;
        for (index, Asset { path, files: _ }) in sandbox.assets.iter().enumerate() {
            if let Err(why) = assets.holds(path) {
                let at = sandbox.at().token("assets").token(index).token("path");
                unheld.push(ParseError {
                    at: At {
                        ir: at,
                        source: None,
                    },
                    message: format!(
                        "role `{}` holds an asset at `{path}`, where provider `{on}` holds none: \
                         {why}",
                        sandbox.name
                    ),
                    label: None,
                    why: Vec::new(),
                    help: Vec::new(),
                });
            }
        }
    }
    unheld
}

/// What a run puts on each provider before any sandbox starts, and the directory of its sockets.
pub(crate) struct Published<'p> {
    providers: ByProvider<Hosting<'p>>,
    images: ByRole<ImageRef>,
    assets: assets::Held,
    companions: BTreeMap<RunnerId, WithCompanions<'p>>,
    sockets: Sockets,
}

/// Starts, records and deletes the sandboxes of one run.
pub(crate) struct Sandboxes<'p, H: Host> {
    pub(crate) run: &'p RunTag,
    pub(crate) placed: &'p Placed,
    published: Published<'p>,
    dialer: &'p Dialer,
    record: &'p Path,
    pub(crate) host: &'p H,
    pub(crate) logged: Vec<log::Entry>,
    pending: Vec<Claim>,
    launches: Launches,
    journal: Journal<Disk<'p, H>>,
    created: Vec<Made<'p>>,
}

struct Made<'p> {
    on: &'p Name,
    id: SandboxId,
    which: Which,
    deleted: bool,
}

struct Hosting<'p> {
    sandboxd: SandboxdRef,
    meeting: Meeting<'p>,
}

impl<'p> Published<'p> {
    /// Stops as interrupted before each publish once a signal has come, as one may take minutes.
    pub(crate) fn create(
        run: &RunTag,
        providers: &ByProvider<&'p dyn Provider>,
        placed: &'p Placed,
        capable: &Capable<'p>,
        sandboxd: &Path,
        private: Option<&Listener>,
        record: &Path,
    ) -> Result<(Self, Vec<log::AssetPublished>), Stopped> {
        let hosts = placed.by_provider(|name| {
            let provider = *providers.get(name);
            let meeting = provider.meeting();
            if matches!(meeting, Meeting::Private(_)) && private.is_none() {
                return Err(Stopped::Failed(format!(
                    "private provider `{name}` has no private listener: bind one for \
                     its sandboxes to dial"
                )));
            }
            let sandboxd = interruption::publish(
                |interrupted| provider.publish_sandboxd(sandboxd, interrupted),
                format_args!("publishing `sandboxd` on provider `{name}` failed"),
            )?;
            Ok(Hosting { sandboxd, meeting })
        })?;
        // Before the images, so that a file that isn't as the workflow pins it fails the run
        // before any image is published.
        let (assets, published_assets) = assets::publish(
            run,
            placed,
            |role| capable.holding.get(&role).copied(),
            || Machine.now(),
            interruption::signal,
        )?;
        let images = super::images(placed, interruption::signal, |on, image, interrupted| {
            providers.get(on).publish_image(image, interrupted)
        })?;
        let listening = &capable.listening;
        let companions = meets::publish_companions(placed, &hosts, listening)?;
        // In the record, so that they go where it goes: `record::create` made it, and checked the
        // path to it, so that no other user may rename entries in it, or above it, as
        // `Sockets::create` needs.
        let sockets =
            Sockets::create(record::sockets(record)).map_err(|error| error.to_string())?;
        let published = Self {
            providers: hosts,
            images,
            assets,
            companions,
            sockets,
        };
        Ok((published, published_assets))
    }
}

impl<'p, H: Host> Sandboxes<'p, H> {
    pub(crate) fn new(
        published: Published<'p>,
        run: &'p RunTag,
        placed: &'p Placed,
        record: &'p Path,
        host: &'p H,
        dialer: &'p Dialer,
    ) -> Result<Self, String> {
        Ok(Self {
            run,
            placed,
            published,
            dialer,
            record,
            host,
            logged: Vec::new(),
            pending: Vec::new(),
            launches: Launches::default(),
            created: Vec::new(),
            journal: Disk::open(host, record, ownership::Writer::new(run.as_str()))?,
        })
    }

    fn hosting(&self, role: RoleId) -> &Hosting<'p> {
        self.published
            .providers
            .get(&self.placed.placement(role).provider)
    }

    pub(crate) fn operations(&self, role: RoleId) -> Option<&'p dyn provider::command::Operations> {
        match self.hosting(role).meeting {
            Meeting::Local(_) => None,
            Meeting::Private(service) => Some(service.operations()),
            Meeting::Listen { service, .. } => Some(service.operations()),
        }
    }

    pub(crate) fn payload(&self, payload: decision::PayloadRef) -> record::Stored {
        record::Stored::in_dir(&self.record.join("payloads"), payload)
    }

    pub(crate) fn workflow(&self) -> &'p Workflow {
        self.placed.workflow()
    }

    pub(crate) fn on(&self, which: Which) -> &'p Name {
        &self.placed.placement(which.role()).provider
    }

    fn remember(&mut self, which: Which, id: &SandboxId) {
        self.created.push(Made {
            on: self.on(which),
            which,
            id: id.clone(),
            deleted: false,
        });
    }

    pub(crate) fn after_delete(
        &mut self,
        which: Which,
        id: &SandboxId,
        deleted: Result<(), Undeleted>,
    ) -> Result<(), String> {
        let recorded = self.record(self.on(which), std::slice::from_ref(id), &deleted);
        crate::failed_also(deleted.context("deleting the sandbox failed"), recorded)
    }

    pub(crate) fn issue(&mut self, which: Which) -> Result<(), String> {
        self.launches
            .issue(which, self.placed, |launch| self.journal.issue(launch))
    }

    pub(crate) fn cleanup(&self, slot: u64) -> Result<crate::execution::cleanup::Cleanup, String> {
        let remaining: Vec<_> = self
            .created
            .iter()
            .filter(|made| !made.deleted)
            .map(|made| {
                self.pending
                    .iter()
                    .find(|claim| claim.provider == *made.on && claim.id == made.id)
                    .cloned()
                    .unwrap_or_else(|| Claim::known(made.on, &made.id))
            })
            .map(Ownership::Assigned)
            .chain(self.launches.outstanding())
            .collect();
        crate::execution::cleanup::Cleanup::new(slot, self.placed, remaining)
    }
}

impl<H: Host> Receipts for Sandboxes<'_, H> {
    fn persist(&mut self, claim: &Claim) -> Result<(), String> {
        self.journal.persist(claim)?;
        if let Some(which) = self.launches.located(claim) {
            self.remember(which, &claim.id);
        }
        self.pending
            .retain(|pending| pending.provider != claim.provider || pending.id != claim.id);
        Ok(())
    }

    fn record(
        &mut self,
        name: &Name,
        ids: &[SandboxId],
        deleted: &Result<(), Undeleted>,
    ) -> Result<(), String> {
        let workflow = self.workflow();
        let mut result = Ok(());
        for id in ids {
            let made = self
                .created
                .iter_mut()
                .find(|made| made.on == name && &made.id == id);
            let removed = deleted
                .as_ref()
                .err()
                .and_then(|failure| failure.why(id))
                .is_none();
            if removed {
                self.logged.push(log::Entry::Deleted(Deleted {
                    sandbox: made.as_ref().map(|item| item.which.name()),
                    provider: name.clone(),
                    id: id.clone(),
                }));
            }
            if let Some(made) = made {
                made.deleted = removed;
                let slot = made.which.record_dir(workflow);
                result =
                    crate::failed_also(result, self.journal.known(&slot, name, id, Some(removed)));
            }
        }
        result
    }
}
