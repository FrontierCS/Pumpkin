//! The driver advances sockets, files and provider operations on one thread.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::io::Write as _;
use std::ops::ControlFlow;
use std::time::Duration;

use carrier::attested::{Admissions, Listener};
use carrier::socket::Poll;
use provider::UnixTime;
use stdx::Context as _;
use stdx::reactor::Interest;
use stdx::time::Clock as _;
use tls::streams::{Dns, Watch as _};

use super::cleanup::Cleanup;
use super::commands::Job;
use super::ledger::{Assigned, Registration};
use super::provision::{Live, Provision};
use super::{Endpoint, Io, Ready, Shutdown, Work};
use crate::log::Failure;
use crate::log::uring::{Completion as FileReady, Files};
use crate::model::{self, Written};
use crate::sandbox::{Connection, Sandboxes};
use crate::{Durable, Host, LOOK, Stopped, failed_also, interruption};

mod cloud;
mod ledger;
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
    models: model::Pending,
    poll: Poll,
    judge: Option<(u64, carrier::Carried)>,
    upstreams: Upstreams,
    tunnels: Tunnels,
    origin: UnixTime,
    provision: Provision<'p, Connection>,
    cleanup: Option<Box<Cleanup>>,
    ledger: ledger::Writer,
    cloud: cloud::Cloud<'s>,
    immediate: Vec<Ready>,
    log: &'a File,
    ring: Option<&'a mut Files>,
    late: &'a mut Option<Result<(), Failure>>,
    live: BTreeMap<u64, Live>,
    private: Option<Admissions>,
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

pub(super) fn with<H: Host + Sync>(
    (sandboxes, plans, private): (
        &mut Sandboxes<'_, H>,
        crate::sandbox::Plans<'_>,
        Option<Listener>,
    ),
    journal: crate::record::claim::Journal<crate::record::claim::Disk<'_, H>>,
    clock: &H::Clock,
    origin: UnixTime,
    log: &File,
    late: &mut Option<Result<(), Failure>>,
    run: impl FnOnce(&mut dyn Shutdown) -> Result<(), Stopped>,
) -> Result<(), Stopped> {
    let kernel_log = sandboxes.host.kernel_data_sync().then_some(log);
    let (mut poll, mut ring) = devices(kernel_log).context("opening the execution poller")?;
    let workflow = sandboxes.workflow();
    let provision = Provision::new(plans);
    let models = model::Pending::default();
    let host = sandboxes.host;
    let dir = sandboxes.record;
    let result = ledger::with(sandboxes.placed, host, dir, journal, |ledger| {
        ledger.watch(&mut poll)?;
        let dns = Dns::default();
        let mut linux = Linux {
            sandboxes,
            clock,
            models: models.clone(),
            private: private
                .map(|listener| listener.attach(&mut poll))
                .transpose()
                .context("watching private presentations")?,
            origin,
            provision,
            cleanup: None,
            ledger,
            cloud: cloud::Cloud::default(),
            immediate: Vec::new(),
            upstreams: Upstreams::new(workflow, dns.clone())
                .context("loading the upstream resolver")?,
            tunnels: Tunnels::new(dns),
            poll,
            judge: None,
            log,
            ring: ring.as_mut(),
            late,
            live: BTreeMap::new(),
        };
        run(&mut linux)
    });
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
        self.tunnels.cancel(&mut self.poll, id)?;
        if let Some(private) = &mut self.private {
            private.cancel(&mut self.poll, id)?;
        }
        self.poll.close(id)
    }

    fn dispose(&mut self, id: u64, reason: &str) -> Result<Option<Ready>, String> {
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
        if let Some(service) = self.sandboxes.operations(live.which.role()) {
            self.cloud
                .submit(Job::delete(id, service, self.sandboxes.run, live));
            Ok(())
        } else {
            self.provision
                .delete(id, live, self.sandboxes.run, self.clock.now())
        }
    }
}

impl<H: Host> Shutdown for Linux<'_, '_, '_, H> {
    fn begin_drain(&mut self) {
        self.provision.draining = true;
        self.provision.active.retain(|_, job| job.drain());
        self.cloud.begin_drain();
    }

    fn drain_providers(
        &mut self,
        settled: Result<(), String>,
    ) -> ControlFlow<Result<(), String>, Result<(), String>> {
        ControlFlow::Break(failed_also(settled, self.wait_for_providers()))
    }

    fn start_sweep(&mut self) -> Result<Option<Result<(), String>>, String> {
        self.begin_sweep(0)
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
    ) -> Result<Vec<u64>, String> {
        let timeout = self
            .tunnels
            .prepare(&mut self.poll, self.clock.now(), timeout)
            .context("watching sandbox tunnels")?;
        let mut sockets =
            self.poll_providers(timeout.min(self.clock.look().unwrap_or(LOOK)), completions)?;
        let arrivals = self
            .tunnels
            .advance(&mut self.poll, self.clock.now(), &mut sockets)
            .context("advancing sandbox tunnels")?;
        for arrival in arrivals {
            if let Arrival::Socket(id) = arrival {
                sockets.push(id);
            }
        }
        // File completions drain separately after the sockets.
        for token in sockets.extract_if(.., |token| *token >= Poll::EXTERNAL.start) {
            self.poll.close(token).context("closing an unused watch")?;
        }
        Ok(sockets)
    }
}

impl<H: Host> Io for Linux<'_, '_, '_, H> {
    fn exchange(&self, number: u64) -> Box<dyn model::Captured> {
        model::polled(
            self.sandboxes.record,
            number,
            self.clock.clone(),
            self.models.clone(),
        )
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
        self.receipts(&mut events, ready)?;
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

    fn hold_judge(&mut self, id: u64) -> io::Result<()> {
        if self.tunnels.contains(id) {
            self.tunnels.hold(id)?;
        } else if let Some(stream) = self.poll.detach(id)? {
            assert!(self.judge.replace((id, stream)).is_none());
        }
        Ok(())
    }

    fn close(&mut self, id: u64) -> io::Result<()> {
        self.judge.take_if(|(judge, _)| *judge == id);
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
