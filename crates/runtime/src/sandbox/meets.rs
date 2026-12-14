//! How a new sandbox meets the gateway, as its provider's [`Meeting`](provider::Meeting) says.

use std::collections::BTreeMap;
use std::io;

use carrier::socket::SocketListener;
use carrier::tunnel::{Handshake, Unreached};
use placement::{ByProvider, Placed};
use provider::{Admits, CompanionImages, ListenDials, Meeting, Provider};
use schema::ir::Name;
use schema::sandbox::SocketDial;
use schema::workflow::RunnerId;

use super::{Hosting, Sandboxes, Which};
use crate::sandbox::tunnel::{self, Registrations, WithCompanions};
use crate::{Host, Stopped, interruption};

pub(crate) enum Connection {
    Tunnel(Box<Registrations<Handshake>>),
    Listening(SocketListener),
    Check(Admits),
}

impl<H: Host> Sandboxes<'_, H> {
    pub(crate) fn listen(&self, name: &Name) -> Result<(SocketDial, SocketListener), String> {
        self.published
            .sockets
            .listen(name)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn issue_tunnels(
        &self,
        which: Which,
    ) -> io::Result<(ListenDials, Registrations<Unreached>)> {
        let companions = match which {
            Which::Lease(_, runner, _) => self.published.companions.get(&runner),
            _ => None,
        };
        tunnel::issue(self.dialer.issue()?, companions, |name| {
            self.dialer.relayed(name)
        })
    }
}

pub(crate) type Listening<'p> = BTreeMap<RunnerId, &'p dyn CompanionImages>;

pub(crate) fn listening<'p>(
    placed: &Placed,
    providers: &ByProvider<&'p dyn Provider>,
) -> Result<Listening<'p>, String> {
    tunnel::listening(placed, |name| {
        let provider: &'p dyn Provider = *providers.get(name);
        match provider.meeting() {
            Meeting::Listen { companions, .. } => Some(companions),
            Meeting::Local(_) | Meeting::Private(_) => None,
        }
    })
}

/// Publishes the images of each runner's companions, a runner's in one batch, on the provider that
/// `listening` gives it. Returns each runner that declares companions, with them, each companion
/// for each declared runner.
///
/// Stops as interrupted before each batch once a signal has come.
pub(super) fn publish_companions<'p>(
    placed: &'p Placed,
    providers: &ByProvider<Hosting<'p>>,
    listening: &Listening<'p>,
) -> Result<BTreeMap<RunnerId, WithCompanions<'p>>, Stopped> {
    tunnel::publish(placed, listening, |publisher, on, role, images| {
        interruption::publish(
            |interrupted| {
                publisher.publish_companion_images(images, &providers.get(on).sandboxd, interrupted)
            },
            format_args!(
                "publishing the images of role `{role}`'s companions on provider `{on}` failed"
            ),
        )
    })
}
