//! The owner polls sockets and receives completions from blocking file operations.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use carrier::attested::{Admissions, Listener};
use carrier::socket::Poll;
use provider::UnixTime;
use stdx::Context as _;
use stdx::net::dns::Resolver;
use stdx::reactor::Interest;
use stdx::time::Clock as _;
use tls::streams::{Dns, Watch as _};

use super::cleanup::Cleanup;
use super::commands::Job;
use super::ledger::{Assigned, Registration};
use super::provision::{Live, Provision};
use super::{Endpoint, Io, Ready, Shutdown, Work};
use crate::log::{Failure, Sink};
use crate::sandbox::{Connection, Sandboxes};
use crate::{Host, LOOK, Stopped, failed_also, interruption, model};

mod cloud;
mod files;
mod ledger;
mod listener;
mod service;
mod tools;
mod tunnel;
mod upstream;
mod worker;
use tunnel::{Arrival, Tunnels};
use upstream::Upstreams;

struct Linux<'a, 's, 'p, H: Host> {
    sandboxes: &'a mut Sandboxes<'s, H>,
    clock: &'a H::Clock,
    poll: Poll,
    held: BTreeMap<u64, carrier::Carried>,
    upstreams: Upstreams<'a>,
    tunnels: Tunnels<'a>,
    origin: UnixTime,
    provision: Provision<'p, Connection>,
    cleanup: Option<Box<Cleanup>>,
    provider_wake: worker::Wake,
    local: Option<Local>,
    ledger: ledger::Writer,
    cloud: cloud::Cloud<'s>,
    immediate: Vec<Ready>,
    files: files::Files<'a>,
    live: BTreeMap<u64, Live>,
    private: Option<Admissions>,
}

struct Local {
    provider: service::ProviderIo,
    listeners: listener::Worker,
}

// A completed operation can fail without preventing the remaining operations
// from making progress. Only a failure to drive them should stop the drain.
struct Batch<'a> {
    ready: &'a mut Vec<Ready>,
    result: Result<(), String>,
}

impl Batch<'_> {
    fn collect<T>(
        ready: &mut Vec<Ready>,
        poll: impl FnOnce(&mut Batch<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut batch = Batch {
            ready,
            result: Ok(()),
        };
        failed_also(poll(&mut batch), batch.result)
    }

    fn record(&mut self, result: Result<(), String>) {
        self.result = failed_also(std::mem::replace(&mut self.result, Ok(())), result);
    }
}

fn unavailable(error: &io::Error) -> bool {
    use rustix::io::Errno;
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
    ) || matches!(
        Errno::from_io_error(error),
        Some(Errno::NOSYS | Errno::INVAL)
    )
}

fn poller() -> Result<Poll, String> {
    match Poll::ring() {
        Err(error) if unavailable(&error) => Poll::new(),
        result => result,
    }
    .context("opening the execution poller")
}

pub(super) fn with<H: Host + Sync>(
    (sandboxes, plans, private): (
        &mut Sandboxes<'_, H>,
        crate::sandbox::Plans<'_>,
        Option<Listener>,
    ),
    ownership: (
        crate::record::claim::Journal<crate::record::claim::Disk<'_, H>>,
        crate::sandbox::Inventory,
    ),
    clock: &H::Clock,
    origin: UnixTime,
    log: impl Sink + Send,
    late: &mut Option<Result<(), Failure>>,
    run: impl FnOnce(&mut dyn Shutdown) -> Result<(), Stopped>,
) -> Result<(), Stopped> {
    let mut poll = poller()?;
    let workflow = sandboxes.workflow();
    let (journal, inventory) = ownership;
    let mut provision = Provision::new(plans);
    provision.admissions.inventory = inventory;
    let host = sandboxes.host;
    let dir = sandboxes.record;
    let cancelled = AtomicBool::new(false);
    let outcome = std::thread::scope(|scope| {
        let provider_wake = worker::Wake::new(u64::MAX - 1)?;
        provider_wake.watch(&mut poll)?;
        let local = if provision.plans.is_empty() {
            None
        } else {
            Some(Local {
                provider: service::start(scope, &provider_wake)?,
                listeners: listener::start(scope, &provider_wake, sandboxes.sockets())?,
            })
        };
        let ledger =
            ledger::Writer::start(scope, &provider_wake, sandboxes.placed, host, dir, journal)?;
        let tools = tools::Tools::new(scope, &provider_wake, clock)?;
        let models = workflow
            .roles()
            .any(|(role, _)| workflow.model(role).is_some());
        let files = files::Files::start(scope, &mut poll, host, log, dir, &cancelled, models)?;
        let snapshot = if models || sandboxes.uses_tunnels() {
            // A tunnel needs DNS only if its provider returns an endpoint.
            let resolver = Resolver::system();
            if models {
                resolver.as_ref().context("loading the upstream resolver")?;
            }
            Some(resolver)
        } else {
            None
        };
        let dns = snapshot.as_ref().map_or(Dns::System, Dns::Snapshot);
        let mut linux = Linux {
            sandboxes,
            clock,
            private: private
                .map(|listener| listener.attach(&mut poll))
                .transpose()
                .context("watching private presentations")?,
            origin,
            provision,
            cleanup: None,
            provider_wake,
            local,
            ledger,
            cloud: cloud::Cloud::new(tools),
            immediate: Vec::new(),
            upstreams: Upstreams::new(models, dns),
            tunnels: Tunnels::new(dns),
            poll,
            held: BTreeMap::new(),
            files,
            live: BTreeMap::new(),
        };
        let result = run(&mut linux);
        let settled = linux.files.finish(late, &mut linux.sandboxes.logged);
        failed_also(result, settled)
    });
    if outcome.is_ok() && late.is_some() {
        return Err(Stopped::Failed(
            "execution ended before a log append completed".into(),
        ));
    }
    outcome
}

impl<H: Host> Linux<'_, '_, '_, H> {
    fn register(
        &mut self,
        id: u64,
        made: Registration<Connection>,
    ) -> Result<Option<Ready>, String> {
        let Assigned {
            live,
            by,
            connection,
            ..
        } = match made {
            Ok(assigned) => assigned,
            Err(failure) => {
                self.withdraw(id).context("retiring an uncreated sandbox")?;
                return Ok(Some(Ready::StartFailed(id, failure)));
            }
        };
        if self.provision.draining {
            return Ok(None);
        }
        let registered = match connection {
            Err(reason) => Err(reason),
            Ok(connection) => match connection {
                Connection::Tunnel(handshake) => {
                    self.tunnels
                        .start(&mut self.poll, id, *handshake, self.clock.now())
                }
                Connection::Listening(listener) => self.poll.listen(id, listener),
                Connection::Check(check) => self
                    .private
                    .as_mut()
                    .ok_or("missing private listener")?
                    .check(id, check),
            }
            .context("watching the sandbox's socket"),
        };
        let placement = self.sandboxes.placed.placement(live.which.role());
        self.live.insert(id, live);
        if let Err(reason) = registered {
            return self.dispose(id, &reason);
        }
        self.provision.watch(id, by, self.clock.now(), placement);
        Ok(None)
    }

    fn admissions(&mut self, events: &mut Vec<u64>, ready: &mut Vec<Ready>) -> Result<(), String> {
        let arrivals = self
            .tunnels
            .advance(&mut self.poll, self.clock.now(), events)
            .context("advancing sandbox tunnels")?;
        for arrival in arrivals {
            match arrival {
                Arrival::Admission(id, connected) => ready.extend(self.admitted(id, connected)?),
                Arrival::Socket(id) => ready.push(Ready::Socket(id)),
            }
        }
        if let Some(private) = &mut self.private {
            let met = private
                .advance(&mut self.poll, events)
                .context("admitting a private sandbox")?;
            for admission in met {
                let id = admission.id;
                let connected = admission
                    .stream
                    .and_then(|stream| self.poll.connect(id, stream));
                ready.extend(self.admitted(id, connected)?);
            }
        }
        Ok(())
    }

    fn admitted(&mut self, id: u64, connected: io::Result<()>) -> Result<Option<Ready>, String> {
        self.cancel_inspection(id)
            .context("closing the task inspection")?;
        // A private admission can expire before creation returns.
        let Some(looks) = self.provision.waiting.remove(&id) else {
            return Ok(None);
        };
        match connected {
            Ok(()) => Ok(Some(Ready::Connected(id))),
            Err(error) => self.dispose(id, &looks.reason(&error)),
        }
    }

    fn socket_ready(&mut self, id: u64) -> Result<Option<Ready>, String> {
        if !self.provision.waiting.contains_key(&id) {
            return Ok(Some(Ready::Socket(id)));
        }
        match self.poll.accept(id) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Ok(()) => {
                self.cancel_inspection(id)
                    .context("retiring the socket inspection")?;
                self.provision.waiting.remove(&id);
                self.poll.pause(id).context("holding the accepted socket")?;
                self.provision.listeners.accept(id);
                Ok(None)
            }
            Err(error) => self.admitted(id, Err(error)),
        }
    }

    fn next_wait(&mut self, upper: Duration) -> Result<Duration, String> {
        let upper = if self.immediate.is_empty() {
            self.provider_wait(upper)
        } else {
            Duration::ZERO
        };
        let mut timeout = self.private.as_ref().map_or(upper, |p| p.timeout(upper));
        timeout = self
            .tunnels
            .prepare(&mut self.poll, self.clock.now(), timeout)
            .context("watching sandbox tunnels")?;
        if !self.upstreams.streams.is_empty() {
            timeout = self
                .upstreams
                .streams
                .prepare(&mut self.poll, self.clock.now(), timeout)
                .context("watching model upstreams")?;
        }
        if let Some((id, due)) = self.provision.next_look(&self.cloud.inspections) {
            let left = due.saturating_sub(self.clock.now());
            if !left.is_zero() {
                return Ok(timeout.min(left));
            }
            let live = &self.live[&id];
            if self.provision.plans.contains_key(&live.which.role()) {
                let time = self.time(self.provision.waiting[&id].by);
                self.provision.inspect(id, live, time)?;
                return Ok(Duration::ZERO);
            }
            self.look_remote(id)?;
            return Ok(Duration::ZERO);
        }
        Ok(timeout)
    }

    fn look_remote(&mut self, id: u64) -> Result<(), String> {
        let live = &self.live[&id];
        let service = self
            .sandboxes
            .operations(live.which.role())
            .ok_or("missing inspection service")?;
        let on = &self.sandboxes.placed.placement(live.which.role()).provider;
        let slots = self.provision.batch(on, &self.live);
        let job = Job::inspect(id, service, self.sandboxes.run, slots);
        let handle = self.cloud.submit(job);
        super::register(&mut self.cloud.inspections, on.clone(), handle);
        Ok(())
    }

    fn looked(
        &mut self,
        results: Vec<(u64, Result<bool, String>)>,
        ready: &mut Vec<Ready>,
    ) -> Result<(), String> {
        for (id, ended) in results {
            if let Some(reason) = self.provision.looked(id, self.clock.now(), ended) {
                self.withdraw(id).context("withdrawing an ended sandbox")?;
                ready.extend(self.dispose(id, &reason)?);
            }
        }
        Ok(())
    }

    fn withdraw(&mut self, id: u64) -> io::Result<()> {
        self.immediate.extend(self.provision.listeners.cancel(id));
        self.tunnels.cancel(&mut self.poll, id)?;
        if let Some(private) = &mut self.private {
            private.cancel(&mut self.poll, id)?;
        }
        self.poll.close(id)
    }

    fn dispose(&mut self, id: u64, reason: &str) -> Result<Option<Ready>, String> {
        self.provision.listeners.close(id);
        let live = self.live.get(&id).ok_or("missing sandbox registration")?;
        let run = self.sandboxes.run;
        self.provision
            .diagnose(id, live, reason, run, self.clock.now(), |reason| {
                let service = self
                    .sandboxes
                    .operations(live.which.role())
                    .ok_or("missing console service")?;
                self.cloud
                    .submit(Job::console(id, service, run, &live.sandbox, reason));
                Ok(())
            })
    }

    fn remove(&mut self, id: u64) -> Result<(), String> {
        let live = self
            .live
            .remove(&id)
            .ok_or_else(|| format!("unknown sandbox {id}"))?;
        self.provision.admissions.inventory.deleting(
            self.sandboxes.placed,
            live.which,
            &live.sandbox,
        );
        if let Some(service) = self.sandboxes.operations(live.which.role()) {
            self.cloud
                .submit(Job::delete(id, service, self.sandboxes.run, live));
            Ok(())
        } else {
            if let Some(write) = self.provision.delete(
                id,
                live,
                self.sandboxes.run,
                self.clock.now(),
                self.sandboxes.placed,
                &mut self.sandboxes.logged,
            )? {
                self.ledger.submit(write)?;
            }
            Ok(())
        }
    }
}

impl<H: Host> Shutdown for Linux<'_, '_, '_, H> {
    fn finish_capture(&mut self) -> Result<Option<model::Completion>, String> {
        self.files.finish_capture().map(Some)
    }

    fn begin_drain(&mut self) {
        self.files.cancel();
        self.provision.draining = true;
        self.provision.listeners.drain();
        self.provision.active.retain(|_, job| job.drain());
        self.cloud.begin_drain();
    }

    fn drain_providers(
        &mut self,
        wait: super::cleanup::WaitFor,
        settled: Result<(), String>,
    ) -> ControlFlow<Result<(), String>, Result<(), String>> {
        ControlFlow::Break(failed_also(settled, self.wait_for_providers(wait)))
    }

    fn start_sweep(&mut self) -> Result<(), String> {
        self.begin_sweep(0)?.unwrap_or(Ok(()))
    }

    fn stop_work(&mut self, keep: &BTreeSet<u64>) -> io::Result<()> {
        self.tunnels.retain(&mut self.poll, keep)?;
        for id in self.live.keys() {
            if !keep.contains(id) {
                self.poll.close(*id)?;
            }
        }
        Ok(())
    }

    fn wait_for_cleanup(
        &mut self,
        timeout: Duration,
        completions: &mut Vec<Ready>,
    ) -> Result<Vec<Ready>, String> {
        let timeout = self
            .tunnels
            .prepare(&mut self.poll, self.clock.now(), timeout)
            .context("watching sandbox tunnels")?;
        let timeout = timeout.min(self.clock.look().unwrap_or(LOOK));
        let mut sockets = Batch::collect(completions, |batch| self.poll_providers(timeout, batch))?;
        let arrivals = self
            .tunnels
            .advance(&mut self.poll, self.clock.now(), &mut sockets)
            .context("advancing sandbox tunnels")?;
        for arrival in arrivals {
            if let Arrival::Socket(id) = arrival {
                sockets.push(id);
            }
        }
        let mut ready = Vec::new();
        self.files.tree_ready(&mut sockets, &mut ready)?;
        for token in sockets.extract_if(.., |token| *token >= Poll::EXTERNAL.start) {
            self.poll.close(token).context("closing an unused watch")?;
        }
        ready.extend(sockets.into_iter().map(Ready::Socket));
        Ok(ready)
    }
}

impl<H: Host> Io for Linux<'_, '_, '_, H> {
    fn tree(
        &mut self,
        request: super::trees::Request,
    ) -> Result<Option<super::trees::Completion>, String> {
        self.files.tree(request)
    }

    fn cancel_load(&mut self) {
        self.files.cancel();
    }

    fn capture(&mut self, request: model::Request) -> Result<Option<model::Completion>, String> {
        self.files.capture(request)
    }

    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn entries(&mut self) -> &mut Vec<crate::Entry> {
        &mut self.sandboxes.logged
    }

    fn submit(&mut self, work: Work) -> Result<(), String> {
        match work {
            Work::Append(batch) => self.files.append(batch),
            Work::Load(load) => self.files.load(load),
            Work::Publish(publication) => self
                .ledger
                .submit(super::ledger::Request::Publish(publication)),
            Work::Create {
                id,
                which,
                ops,
                by,
                expires,
            } => {
                if let Err(why) = self.launch(id, which, ops, by, expires) {
                    self.withdraw(id).context("cancelling provider startup")?;
                    self.immediate.push(Ready::StartFailed(
                        id,
                        crate::sandbox::StartFailure::Released(why),
                    ));
                }
                Ok(())
            }
            Work::Delete { id } => {
                // After interruption the sweep owns all remaining sandboxes.
                if self.provision.draining {
                    return Ok(());
                }
                self.provision.listeners.close(id);
                self.poll
                    .close(id)
                    .context("closing the sandbox's socket")?;
                self.remove(id)
            }
            Work::Verify { id } => {
                if let Some(done) = self.begin_sweep(id)? {
                    self.immediate.push(Ready::WorkFinished(done));
                }
                Ok(())
            }
        }
    }

    fn wait(&mut self, timeout: Duration, ready: &mut Vec<Ready>) -> Result<(), Stopped> {
        interruption::check()?;
        let timeout = timeout.min(self.clock.look().unwrap_or(LOOK)).min(LOOK);
        self.start_listener()?;
        let timeout = self.next_wait(timeout)?;
        let timeout = self.cloud.prepare(
            self.clock.now(),
            timeout,
            &mut self.provision.admissions.inventory,
        );
        let mut events = self
            .poll
            .wait(timeout)
            .context("waiting for execution sockets")?;
        interruption::check()?;
        // Clearing after a drain could swallow a wakeup for a reply we just missed.
        self.provider_wake.clear(&mut events)?;
        ready.append(&mut self.immediate);
        // A completed admission retires any inspection in the same poll batch.
        for id in events.extract_if(.., |id| *id < Poll::EXTERNAL.start) {
            ready.extend(self.socket_ready(id)?);
        }
        self.complete_listener(ready)?;
        Batch::collect(ready, |batch| self.providers(&mut events, batch))?;
        if !self.upstreams.streams.is_empty() {
            self.upstreams
                .advance(&mut self.poll, self.clock.now(), &mut events, ready)
                .context("advancing model upstreams")?;
        }
        self.admissions(&mut events, ready)?;
        Batch::collect(ready, |batch| self.commands(&mut events, batch))?;
        Batch::collect(ready, |batch| self.receipts(batch))?;
        self.files.receive(&mut events, ready)?;
        Ok(())
    }

    fn upstream_open(&mut self, id: u64, endpoint: &Endpoint, by: Duration) -> io::Result<()> {
        self.upstreams
            .open(&mut self.poll, id, endpoint, self.clock.now(), by)
    }

    fn upstream_read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.upstreams.streams.read(id, buf)
    }

    fn upstream_write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        self.upstreams.streams.write(id, bytes)
    }

    fn upstream_watch(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()> {
        self.upstreams.streams.watch(id, interest)
    }

    fn upstream_close(&mut self, id: u64) -> io::Result<()> {
        self.upstreams.streams.close(&mut self.poll, id)
    }

    fn read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.tunnels.contains(id) {
            return self.tunnels.read(id, buf);
        }
        self.poll.read(id, buf)
    }

    fn write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        if self.tunnels.contains(id) {
            return self.tunnels.write(id, bytes);
        }
        self.poll.write(id, bytes)
    }

    fn interest(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()> {
        if self.tunnels.contains(id) {
            return self.tunnels.interest(id, interest);
        }
        if self.held.contains_key(&id) {
            return Ok(());
        }
        match interest {
            Some(interest) => self.poll.interest(id, interest),
            None => self.poll.pause(id),
        }
    }

    fn hold_connection(&mut self, id: u64) -> io::Result<()> {
        if self.tunnels.contains(id) {
            self.tunnels.hold(id)?;
        } else if let Some(stream) = self.poll.detach(id)? {
            assert!(self.held.insert(id, stream).is_none());
        }
        Ok(())
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        self.held.remove(&id);
        self.withdraw(id)?;
        self.provision.admissions.cancel(id);
        self.cancel_inspection(id)?;
        if let Some(job) = self.provision.active.get_mut(&id) {
            job.cancel();
        } else {
            self.cancel_launch(id);
        }
        if let Some(reason) = self.provision.stopped(id, self.clock.now()) {
            let event = self.dispose(id, &reason).map_err(io::Error::other)?;
            self.immediate.extend(event);
        }
        Ok(())
    }
}
