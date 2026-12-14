//! A provider can yield between durable ownership checkpoints and the receipt of a create.

use std::collections::BTreeMap;
use std::time::Duration;

use provider::{Checkpoint, Create, Created, Meeting, UnixTime};
use stdx::Context as _;

use super::{Published, Sandboxes, Which, provider_role};
use crate::record::claim::Claim;
use crate::sandbox::{self, Creation, Plans};
use crate::{Host, Stopped, interruption, log};

impl<'p> Published<'p> {
    pub(crate) fn plans(
        &self,
        run: &provider::RunTag,
        placed: &placement::Placed,
    ) -> Result<Plans<'p>, Stopped> {
        let workflow = placed.workflow();
        let mut plans = BTreeMap::new();
        for (role, sandbox) in workflow.roles() {
            interruption::check()?;
            let on = &placed.placement(role).provider;
            if let Meeting::Local(prepare) = self.providers.get(on).meeting {
                let request = provider_role(workflow, role, workflow.capacity().instances(role));
                let plan = prepare
                    .prepare(run, &request, self.images.get(role))
                    .context(format_args!(
                        "preparing role `{}` on provider `{on}`",
                        sandbox.name
                    ))?;
                plans.insert(role, sandbox::Plan::Local(plan));
            }
        }
        Ok(plans)
    }
}

impl<'p, H: Host> Sandboxes<'p, H> {
    pub(crate) fn request(
        &self,
        which: Which,
        ops: bool,
        by: UnixTime,
        hard_end: UnixTime,
    ) -> (Meeting<'p>, Create) {
        let role = which.role();
        let hosting = self.hosting(role);
        let mut request = which.request(
            self.run,
            self.placed,
            self.published.images.get(role).clone(),
            hosting.sandboxd.clone(),
            ops,
            (by, hard_end),
        );
        request.assets = self
            .published
            .assets
            .get(&role)
            .cloned()
            .unwrap_or_default();
        (hosting.meeting, request)
    }

    pub(crate) fn checkpoint(
        &mut self,
        which: Which,
        claim: &mut Option<Claim>,
        step: Checkpoint<'_>,
    ) -> Result<(), String> {
        self.launches
            .checkpoint(which, self.placed, claim, step, |slot, next, previous| {
                self.journal.checkpoint(slot, next, previous)
            })
    }

    pub(crate) fn created<T>(
        &mut self,
        which: Which,
        began: Duration,
        at: Duration,
        claim: Option<Claim>,
        result: Result<(Created, T), String>,
    ) -> Result<Creation<T>, String> {
        let on = self.on(which);
        let workflow = self.workflow();
        let report = |phases| {
            self.logged.push(log::Entry::Created {
                sandbox: which.name(),
                began,
                phases,
                at,
            });
        };
        let result = sandbox::created(claim.as_ref(), result, report, |id| {
            let slot = which.record_dir(workflow);
            self.journal.known(&slot, on, id, None)
        });
        if let Some(claim) = claim {
            self.launches.assigned(which);
            self.remember(which, &claim.id);
            if !matches!(&result, Ok(Creation::Assigned { .. })) {
                self.pending.push(claim);
            }
        }
        result
    }
}
