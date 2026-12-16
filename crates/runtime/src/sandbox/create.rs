//! A provider can yield between durable ownership checkpoints and the receipt of a create.

use provider::{Create, Meeting, UnixTime};
use stdx::Context as _;

use super::{Published, Sandboxes, Which, provider_role};
use crate::sandbox::{Control, Controls};
use crate::{Host, Stopped, interruption};

impl<'p> Published<'p> {
    pub(crate) fn controls(
        &self,
        run: &provider::RunTag,
        placed: &placement::Placed,
    ) -> Result<Controls<'p>, Stopped> {
        let workflow = placed.workflow();
        workflow.by_role(|(role, sandbox)| {
            interruption::check()?;
            let on = &placed.placement(role).provider;
            Ok(match self.providers.get(on).meeting {
                Meeting::Local(prepare) => {
                    let request =
                        provider_role(workflow, role, workflow.capacity().instances(role));
                    let plan = prepare.prepare(run, &request, self.images.get(role));
                    interruption::check()?;
                    Control::Local(plan.context(format_args!(
                        "preparing role `{}` on provider `{on}`",
                        sandbox.name
                    ))?)
                }
                Meeting::Private(service) => Control::Remote(service.operations()),
                Meeting::Listen { service, .. } => Control::Remote(service.operations()),
            })
        })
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
}
