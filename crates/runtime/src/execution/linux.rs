//! The driver advances sockets, files and provider operations on one thread.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use carrier::attested::{Admissions, Listener};
use carrier::socket::Poll;
use provider::UnixTime;
use stdx::Context as _;
use stdx::reactor::Interest;
use stdx::time::Clock as _;
use tls::streams::{Dns, Watch as _};

use super::cleanup::Cleanup;
use super::provision::{Live, Provision, Start};
use super::{Endpoint, Io, Ready, Shutdown, Work};
use crate::log::Failure;
use crate::log::uring::{Completion as FileReady, Files};
use crate::model::{self, Written};
use crate::sandbox::{Connection, Creation, Sandboxes, Which};
use crate::{Durable, Host, LOOK, Stopped, failed_also, interruption};

mod cloud;
mod service;
mod tools;
mod tunnel;
mod upstream;
use tunnel::{Arrival, Tunnels};
use upstream::Upstreams;

const FILES: u64 = u64::MAX;

struct Linux<'a, 's, 'p, H: Host> {
    sandboxes: &'a mut Sandboxes<'s, H>,
    clock: &'a H::Clock,
    record: &'a Path,
    models: model::Pending,
    poll: Poll,
    upstreams: Upstreams,
    tunnels: Tunnels,
    origin: UnixTime,
    provision: Provision<'p>,
    cleanup: Option<Cleanup>,
    cloud: cloud::Cloud<'s>,
    listeners: BTreeMap<u64, carrier::socket::SocketListener>,
    immediate: Vec<Ready>,
    log: &'a File,
    stopped: bool,
    ring: Option<&'a mut Files>,
    late: &'a mut Option<Result<(), Failure>>,
    starting: BTreeMap<u64, Duration>,
    live: BTreeMap<u64, Live>,
    private: Option<Admissions>,
    listing: bool,
}

// A host can disable io_uring or lack the required kernel features. Choose
// once, before any request could need draining on the original queue.
fn devices(log: Option<&File>) -> io::Result<(Poll, Option<Files>)> {
    let ring = || {
        let mut poll = Poll::ring()?;
        let files = log.map(Files::new).transpose()?;
        if let Some(files) = &files {
            poll.watch(FILES, files)?;
        }
        Ok((poll, files))
    };
    match ring() {
        Err(error) if unavailable(&error) => Ok((Poll::new()?, None)),
        result => result,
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

pub(super) fn with<H: Host, T>(
    (sandboxes, plans, private): (
        &mut Sandboxes<'_, H>,
        crate::sandbox::Plans<'_>,
        Option<Listener>,
    ),
    clock: &H::Clock,
    origin: UnixTime,
    record: &Path,
    log: &File,
    late: &mut Option<Result<(), Failure>>,
    run: impl FnOnce(&mut dyn Shutdown) -> Result<T, Stopped>,
) -> Result<T, Stopped> {
    let kernel_log = sandboxes.host.kernel_data_sync().then_some(log);
    let (mut poll, mut ring) = devices(kernel_log).context("opening the execution poller")?;
    let workflow = sandboxes.workflow();
    let provision = Provision::new(plans, sandboxes.placed);
    let models = model::Pending::default();
    let result = {
        let dns = Dns::default();
        let mut linux = Linux {
            sandboxes,
            clock,
            record,
            models: models.clone(),
            private: private
                .map(|listener| listener.attach(&mut poll))
                .transpose()
                .context("watching private presentations")?,
            origin,
            provision,
            cleanup: None,
            cloud: cloud::Cloud::default(),
            listeners: BTreeMap::new(),
            immediate: Vec::new(),
            upstreams: Upstreams::new(workflow, dns.clone())
                .context("loading the upstream resolver")?,
            tunnels: Tunnels::new(dns),
            listing: false,
            poll,
            log,
            stopped: false,
            ring: ring.as_mut(),
            late,
            starting: BTreeMap::new(),
            live: BTreeMap::new(),
        };
        let outcome = run(&mut linux);
        linux.stopped = true;
        let drained = linux.drain_providers();
        let cleanup = linux.finish_run();
        failed_also(failed_also(outcome, drained), cleanup)
    };
    let settled = settle(sandboxes, ring, late, models.take());
    let outcome = failed_also(result, settled);
    if outcome.is_ok() && late.is_some() {
        return Err(Stopped::Failed(
            "execution ended before a log append completed".into(),
        ));
    }
    outcome
}

fn settle(
    sandboxes: &mut Sandboxes<'_, impl Host>,
    ring: Option<Files>,
    late: &mut Option<Result<(), Failure>>,
    models: Vec<Written>,
) -> Result<(), String> {
    let mut settled = Ok(());
    if let Some(mut ring) = ring {
        match ring.finish() {
            Ok(false) => {}
            Ok(true) => *late = Some(Ok(())),
            Err(error) => *late = Some(Err(error)),
        }
        if !models.is_empty() {
            settled = ring
                .submit(Vec::new(), false, models)
                .and_then(|()| ring.finish())
                .map(drop)
                .context("syncing abandoned model exchanges");
        }
        sandboxes.logged.extend(ring.notes());
    } else {
        sync_models(sandboxes, &models);
    }
    settled
}

fn sync_models(sandboxes: &mut Sandboxes<'_, impl Host>, models: &[Written]) {
    let host = sandboxes.host;
    for model in models {
        if let Err(error) = host.sync(&model.file, Durable::Data) {
            sandboxes.logged.push(model.failure(&error));
        }
    }
}

impl<H: Host> Linux<'_, '_, '_, H> {
    fn append(&mut self, line: Vec<u8>, durable: bool) {
        let models = self.models.take();
        if let Some(ring) = &mut self.ring {
            if let Err(error) = ring.submit(line, durable, models) {
                *self.late = Some(Err(error));
            }
            return;
        }
        sync_models(self.sandboxes, &models);
        *self.late = Some(
            self.log
                .write_all(&line)
                .map_err(Failure::Append)
                .and_then(|()| {
                    if durable {
                        self.sandboxes
                            .host
                            .sync(self.log, Durable::Data)
                            .map_err(Failure::Sync)?;
                    }
                    Ok(())
                }),
        );
    }

    fn file_ready(&mut self, ready: &mut Vec<Ready>) -> Result<(), String> {
        let files = self.ring.as_mut().ok_or("unexpected file wakeup")?;
        match files.complete() {
            Ok(FileReady::Pending) => {}
            Ok(FileReady::Loaded(id, bytes)) => ready.push(Ready::Loaded(id, bytes)),
            Ok(FileReady::Appended) => *self.late = Some(Ok(())),
            Err(error) => *self.late = Some(Err(error)),
        }
        self.sandboxes.logged.extend(files.notes());
        // Start a queued read before the next log batch can take the ring.
        files.start_read().context("starting a payload read")
    }

    fn load(&mut self, job: decision::JobId, payload: decision::PayloadRef) -> Result<(), String> {
        let Some(files) = &mut self.ring else {
            let result = self
                .sandboxes
                .payload(payload)
                .read()
                .map(Vec::into_boxed_slice);
            self.immediate.push(Ready::Loaded(job, result));
            return Ok(());
        };
        if let Err(error) = files.load(job, self.sandboxes.payload(payload)) {
            self.immediate.push(Ready::Loaded(job, Err(error)));
        }
        files.start_read().context("starting a payload read")
    }

    fn begin_create(
        &mut self,
        id: u64,
        which: Which,
        ops: bool,
        by: Duration,
        expires: Duration,
    ) -> Result<(), String> {
        self.starting.insert(id, by);
        if let Err(why) = self.launch(id, which, ops, by, expires) {
            self.starting.remove(&id);
            self.withdraw(id).context("cancelling provider startup")?;
            self.immediate.push(Ready::StartFailed(id, why));
        }
        Ok(())
    }

    fn register(
        &mut self,
        id: u64,
        start: Start,
        result: Result<(provider::Created, Connection), String>,
    ) -> Result<Option<Ready>, String> {
        let which = start.which;
        let made =
            self.sandboxes
                .created(which, start.began, self.clock.now(), start.claim, result);
        let (sandbox, connection) = match made? {
            Creation::Assigned { .. } if self.stopped => return Ok(None),
            Creation::Assigned { id, connection } => (id, connection),
            Creation::Failed(why) => {
                self.starting.remove(&id);
                self.withdraw(id).context("retiring an uncreated sandbox")?;
                return Ok(Some(Ready::StartFailed(id, why)));
            }
        };
        self.live.insert(id, Live { which, sandbox });
        let connection = match connection {
            Ok(connection) => connection,
            Err(reason) => return self.dispose(id, reason),
        };
        let Some(by) = self.starting.remove(&id) else {
            return self.dispose(id, "the sandbox was stopped during creation".into());
        };
        let registered = match connection {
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
        };
        if let Err(error) = registered {
            return self.dispose(id, format!("watching the sandbox's socket: {error}"));
        }
        self.provision.watch(id, by, self.clock.now());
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
            Err(error) => self.dispose(id, looks.reason(&error)),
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
            connected => self.admitted(id, connected),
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
        if let Some((id, due)) = self.provision.next_look(|id| {
            !self.listing
                || self
                    .provision
                    .plans
                    .contains_key(&self.live[&id].which.role())
        }) {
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
        // A listing can only speak for starts waiting when it was requested.
        let on = self.sandboxes.on(live.which);
        let slots = self
            .provision
            .waiting
            .keys()
            .copied()
            .filter(|id| self.sandboxes.on(self.live[id].which) == on)
            .map(|id| (id, self.live[&id].sandbox.clone()))
            .collect();
        self.inspect_remote(service, slots);
        self.listing = true;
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
                ready.extend(self.dispose(id, reason)?);
            }
        }
        Ok(())
    }

    fn withdraw(&mut self, id: u64) -> io::Result<()> {
        self.tunnels.cancel(&mut self.poll, id)?;
        if let Some(private) = &mut self.private {
            private.cancel(&mut self.poll, id)?;
        }
        self.poll.close(id)
    }

    fn dispose(&mut self, id: u64, reason: String) -> Result<Option<Ready>, String> {
        let live = self.live.get(&id).ok_or("missing sandbox registration")?;
        let failed = self.provision.release(id, live, reason);
        if let Some(service) = self.sandboxes.operations(live.which.role()) {
            self.failed_remote(service, id);
        } else if let Err(error) =
            self.provision
                .console(id, live, self.sandboxes.run, self.clock.now())
        {
            self.startup_console(id, Err(error))?;
        }
        Ok(failed)
    }

    fn startup_console(
        &mut self,
        id: u64,
        console: Result<provider::Console, String>,
    ) -> Result<(), String> {
        self.provision
            .reported(id, &self.live[&id].sandbox, console)?;
        self.remove(id)
    }

    fn remove(&mut self, id: u64) -> Result<(), String> {
        let live = self
            .live
            .remove(&id)
            .ok_or_else(|| format!("unknown sandbox {id}"))?;
        if let Some(service) = self.sandboxes.operations(live.which.role()) {
            self.remove_remote(service, id, live);
            Ok(())
        } else {
            self.delete_local(id, live)
        }
    }

    fn removed(&mut self, id: u64, result: Result<(), String>) -> Result<Ready, String> {
        if self.provision.failed.contains_key(&id) {
            self.starting.remove(&id);
            self.withdraw(id).context("closing failed admission")?;
        }
        self.provision.removed(id, result)
    }
}

impl<H: Host> Shutdown for Linux<'_, '_, '_, H> {
    fn stop_work(&mut self, keep: &BTreeSet<u64>) -> io::Result<()> {
        self.stopped = true;
        self.tunnels.retain(&mut self.poll, keep)?;
        for id in self.live.keys() {
            if !keep.contains(id) {
                self.poll.close(*id)?;
            }
        }
        Ok(())
    }

    fn wait_for_cleanup(&mut self, timeout: Duration) -> io::Result<Vec<u64>> {
        let timeout = self
            .tunnels
            .prepare(&mut self.poll, self.clock.now(), timeout)?;
        let mut sockets = self
            .poll
            .wait(timeout.min(self.clock.look().unwrap_or(LOOK)))?;
        let arrivals = self
            .tunnels
            .advance(&mut self.poll, self.clock.now(), &mut sockets)?;
        for arrival in arrivals {
            if let Arrival::Socket(id) = arrival {
                sockets.push(id);
            }
        }
        // File completions and provider operations drain separately after the sockets.
        for token in sockets.extract_if(.., |token| *token >= Poll::EXTERNAL.start) {
            self.poll.close(token)?;
        }
        Ok(sockets)
    }
}

impl<H: Host> Io for Linux<'_, '_, '_, H> {
    fn exchange(&self, number: u64) -> Box<dyn model::Captured> {
        model::polled(self.record, number, self.clock.clone(), self.models.clone())
    }

    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn entries(&mut self) -> &mut Vec<crate::Entry> {
        &mut self.sandboxes.logged
    }

    fn submit(&mut self, work: Work) -> Result<(), String> {
        match work {
            Work::Append { line, durable } => {
                self.append(line, durable);
                Ok(())
            }
            Work::Load { job, payload } => self.load(job, payload),
            Work::Create {
                id,
                which,
                ops,
                by,
                expires,
            } => self.begin_create(id, which, ops, by, expires),
            Work::Delete { id } => {
                // After interruption the sweep owns all remaining sandboxes.
                if self.stopped {
                    return Ok(());
                }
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
        if let Some(result) = self.late.take() {
            ready.push(Ready::Appended(result));
            return Ok(());
        }
        let timeout = timeout.min(self.clock.look().unwrap_or(LOOK)).min(LOOK);
        let timeout = self.next_wait(timeout)?;
        let timeout = self.cloud.timeout(self.clock.now(), timeout);
        let mut events = self
            .poll
            .wait(timeout)
            .context("waiting for execution sockets")?;
        interruption::check()?;
        ready.append(&mut self.immediate);
        // A completed admission retires any inspection in the same poll batch.
        for id in events.extract_if(.., |id| *id < Poll::EXTERNAL.start) {
            ready.extend(self.socket_ready(id)?);
        }
        self.providers(&mut events, ready)?;
        if !self.upstreams.streams.is_empty() {
            self.upstreams
                .advance(&mut self.poll, self.clock.now(), &mut events, ready)
                .context("advancing model upstreams")?;
        }
        self.admissions(&mut events, ready)?;
        self.commands(&mut events, ready)?;
        for id in events {
            match id {
                FILES => self.file_ready(ready)?,
                _ => return Err("unrecognized execution poll token".to_owned().into()),
            }
        }
        // Keep the receipt until no other error can discard this batch.
        if let Some(result) = self.late.take() {
            ready.insert(0, Ready::Appended(result));
        }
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

    fn interest(&mut self, id: u64, interest: Interest) -> io::Result<()> {
        if self.tunnels.contains(id) {
            return self.tunnels.interest(id, interest);
        }
        self.poll.interest(id, interest)
    }

    fn cancel_load(&mut self, job: decision::JobId) {
        if let Some(files) = &mut self.ring {
            files.cancel(job);
        }
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        self.withdraw(id)?;
        self.cancel_inspection(id)?;
        self.cancel_unsent(id);
        if let Some(job) = self.provision.active.get_mut(&id) {
            job.cancel();
        }
        self.starting.remove(&id);
        if let Some(reason) = self.provision.stopped(id, self.clock.now()) {
            let event = self.dispose(id, reason).map_err(io::Error::other)?;
            self.immediate.extend(event);
        }
        Ok(())
    }
}
