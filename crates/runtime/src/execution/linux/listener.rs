use std::fs;
use std::thread::Scope;
use std::time::Duration;

use carrier::socket::{SocketListener, Sockets};
use stdx::Context as _;
use stdx::reactor::Interest;
use tls::streams::Watch as _;

use super::worker::{self, Wake};
use super::{Connection, Host, Linux, Ready};
use crate::execution::listener::{Bound, Completion, Request};
use crate::execution::provision::Provisioner as _;

pub(super) type Worker = worker::Worker<Request, Completion<SocketListener>>;

pub(super) fn start<'scope>(
    scope: &'scope Scope<'scope, '_>,
    wake: &Wake,
    sockets: &'scope Sockets,
) -> Result<Worker, String> {
    Worker::start(
        scope,
        "local listener",
        wake,
        1,
        move |request| match request {
            Request::Bind(id, name) => {
                let result = sockets.listen(&name).and_then(|(dial, mut listener)| {
                    Ok(Bound {
                        path: listener.defer_unlink()?,
                        dial,
                        listener,
                    })
                });
                Completion::Bound(id, result.map_err(|error| error.to_string()))
            }
            Request::Unlink(id, path) => Completion::Removed(
                id,
                fs::remove_file(&path).context(format_args!("unlinking {}", path.display())),
            ),
        },
    )
}

impl<H: Host> Linux<'_, '_, H> {
    pub(super) fn start_listener(&mut self) -> Result<(), String> {
        if let Some(local) = &mut self.local
            && local.listeners.idle()
            && let Some(request) = self.provision.listeners.next()
        {
            local.listeners.submit(request)?;
        }
        Ok(())
    }

    pub(super) fn complete_listener(&mut self, ready: &mut Vec<Ready>) -> Result<(), String> {
        let Some(local) = &mut self.local else {
            return Ok(());
        };
        let Some(done) = local.listeners.receive()? else {
            return Ok(());
        };
        let now = self.time(Duration::ZERO);
        let result = self.provision.listener(
            done,
            Connection::Listening,
            now,
            &mut self.sandboxes.logged,
        )?;
        if let Some(Ready::Connected(id)) = result {
            self.poll
                .interest(id, Interest::Read)
                .context("watching the accepted socket")?;
        }
        ready.extend(result);
        Ok(())
    }
}
