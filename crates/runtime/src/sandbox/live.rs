use std::collections::BTreeMap;
use std::path::Path;

use carrier::attested::Listener;
use carrier::socket::Sockets;
use carrier::tunnel::Dialer;
use placement::{ByProvider, Placed};
use provider::{Assets, ImageRef, Meeting, Provider, RunTag, SandboxdRef};
use schema::ir::Asset;
use schema::workflow::{At, ByRole, ParseError, ParseErrors, RoleId, RunnerId, Workflow};
use stdx::time::{Clock as _, Machine};

use super::{Which, assets, provider_role};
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

/// What a run puts on each provider before any role starts, and the directory of its sockets.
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
    published: &'p Published<'p>,
    dialer: &'p Dialer,
    pub(crate) record: &'p Path,
    pub(crate) host: &'p H,
    pub(crate) logged: Vec<log::Entry>,
}

struct Hosting<'p> {
    sandboxd: SandboxdRef,
    meeting: Meeting<'p>,
}

impl<'p> Published<'p> {
    /// Stops as interrupted before each publish once a signal has come, as one may take minutes.
    pub(crate) fn create(
        fill: impl FnMut(
            crate::record::claim::Launch,
            &dyn provider::Fill,
        ) -> Result<provider::AssetRef, Stopped>,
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
            placed,
            |role| capable.holding.get(&role).copied(),
            fill,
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
        published: &'p Published<'p>,
        run: &'p RunTag,
        placed: &'p Placed,
        record: &'p Path,
        host: &'p H,
        dialer: &'p Dialer,
    ) -> Self {
        Self {
            run,
            placed,
            published,
            dialer,
            record,
            host,
            logged: Vec::new(),
        }
    }

    pub(crate) fn sockets(&self) -> &'p Sockets {
        &self.published.sockets
    }

    fn hosting(&self, role: RoleId) -> &Hosting<'p> {
        self.published
            .providers
            .get(&self.placed.placement(role).provider)
    }

    pub(crate) fn uses_tunnels(&self) -> bool {
        self.published
            .providers
            .iter()
            .any(|(_, host)| matches!(host.meeting, Meeting::Listen { .. }))
    }

    pub(crate) fn operations(&self, role: RoleId) -> Option<&'p dyn provider::command::Operations> {
        match self.hosting(role).meeting {
            Meeting::Local(_) => None,
            Meeting::Private(service) => Some(service.operations()),
            Meeting::Listen { service, .. } => Some(service.operations()),
        }
    }

    pub(crate) fn workflow(&self) -> &'p Workflow {
        self.placed.workflow()
    }
}
