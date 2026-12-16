use std::time::Duration;

use schema::sandbox::{SOCKET_NAME, SocketDial};
use stdx::reactor::Interest;

use super::{Io, ListenerOperation, Observation, Ready, SimulationFault, World};
use crate::execution::listener::{Bound, Completion, Request};
use crate::execution::provision::Provisioner as _;

impl World<'_> {
    pub(super) fn listeners(&mut self, timeout: &mut Duration) -> Result<Vec<Ready>, String> {
        let mut ready = Vec::new();
        while !self.disk.crashed {
            let (at, done) = if let Some(pending) = self.listener.take() {
                pending
            } else if let Some(request) = self.provision.listeners.next() {
                self.run_listener(request)?
            } else {
                break;
            };
            if at > self.now() {
                self.listener = Some((at, done));
                *timeout = (*timeout).min(at.saturating_sub(self.now()));
                break;
            }
            // Discarding a cancelled socket can complete the drain without
            // delivering a session event.
            if self.provision.draining {
                *timeout = Duration::ZERO;
            }
            let now = self.time(Duration::ZERO);
            let result =
                self.provision
                    .listener(done, |()| Box::new(|_| Ok(())), now, &mut self.logged)?;
            if let Some(Ready::Connected(id)) = result {
                self.interest(id, Some(Interest::Read))
                    .map_err(|e| e.to_string())?;
            }
            ready.extend(result);
        }
        Ok(ready)
    }

    fn run_listener(&mut self, request: Request) -> Result<(Duration, Completion<()>), String> {
        let (id, op) = match request {
            Request::Bind(id, _) => (id, ListenerOperation::Bind),
            Request::Unlink(id, _) => (id, ListenerOperation::Unlink),
        };
        self.storage.observe(Observation::Listener(id, op));
        let result = if self.storage.inject(SimulationFault::FailListener(op)) {
            Err(format!("the local listener failed to {op:?}"))
        } else {
            Ok(())
        };
        let reply = match request {
            Request::Bind(_, name) => {
                let dir = self.sockets.join(name.as_str());
                Completion::Bound(
                    id,
                    result.map(|()| Bound {
                        path: dir.join(SOCKET_NAME),
                        dial: SocketDial { dir },
                        listener: (),
                    }),
                )
            }
            Request::Unlink(_, path) => {
                assert!(path.ends_with(SOCKET_NAME));
                Completion::Removed(id, result)
            }
        };
        if self.storage.inject(SimulationFault::LoseListenerReply(op)) {
            self.disk.crashed = true;
            return Err("the driver stopped before the listener replied".into());
        }
        let mut at = self.now();
        if let Some(fault @ SimulationFault::DelayListenerReply(which, delay)) =
            self.storage.fault.get()
            && op == which
            && self.storage.inject(fault)
        {
            at = at.saturating_add(delay);
        }
        Ok((at, reply))
    }
}
