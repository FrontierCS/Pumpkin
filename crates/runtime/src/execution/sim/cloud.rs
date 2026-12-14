//! A remote provider drives its normal command jobs. Only command completion,
//! the time it takes, and the authenticated connection come from the peer.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use placement::Placed;
use provider::command::{self, Cause, Failure, Operations};
use provider::operation::{self, Action, Input, Operation, Pending, Source, Step, Time};
use provider::simulation::{Backend, Peer, PrivatePeer, TunnelPeer};
use provider::{
    Console, Create, Created, ListenDials, Listened, RunTag, SandboxId, SandboxdRef, Simulated,
};
use schema::sandbox::{
    Listening, PrivateDial, REGISTRATION_GRANT_BYTES, RegistrationGrant, Relayed, TlsIdentity,
};
use sha2::{Digest as _, Sha256};
use stdx::reactor::Interest;

use super::{Memory, Observation, SimulationFault, Which, World};
use crate::execution::commands::{Active, Next, Purpose};
use crate::execution::provision::Provision;
use crate::sandbox::{Plan, Plans, Remote, tunnel};

type Check<'p> = Box<dyn FnOnce(&SandboxId) -> Result<(), String> + 'p>;
type Launch<'p> =
    dyn Fn(&Host<'p>, &Create, Time, Which) -> Result<Pending<'p, Created>, String> + 'p;

#[derive(Clone, Default)]
pub(super) struct Admissions<'p>(Rc<RefCell<BTreeMap<String, Check<'p>>>>);

impl<'p> Admissions<'p> {
    fn register(
        &self,
        made: Created,
        check: impl FnOnce(&SandboxId) -> Result<(), String> + 'p,
    ) -> Result<Created, String> {
        let mut pending = self.0.borrow_mut();
        let std::collections::btree_map::Entry::Vacant(slot) =
            pending.entry(made.id.as_str().to_owned())
        else {
            return Err("duplicate sandbox registration".into());
        };
        slot.insert(Box::new(check));
        Ok(made)
    }
}

impl World<'_> {
    pub(super) fn replan(&mut self) -> Result<(), String> {
        let admissions = Admissions::default();
        let plans = plans(
            self.provider,
            self.placed,
            &self.run,
            &self.storage,
            self.seed,
            &admissions,
        )?;
        self.provision = Provision::new(plans, self.placed);
        self.admissions = admissions;
        Ok(())
    }

    pub(super) fn sandboxd(&self) -> SandboxdRef {
        match self.provider.backend() {
            Backend::Local(_) => "/bin/sandboxd".to_owned().into(),
            Backend::Private { peer, .. } => peer.sandboxd(),
            Backend::Tunnel { peer, .. } => peer.sandboxd(),
        }
    }

    pub(super) fn admit(&self, id: &SandboxId) -> Result<(), String> {
        if matches!(self.provider.backend(), Backend::Local(_)) {
            return Ok(());
        }
        let check = self
            .admissions
            .0
            .borrow_mut()
            .remove(id.as_str())
            .ok_or("missing sandbox registration")?;
        check(id)
    }
}

fn plans<'p>(
    provider: &'p dyn Simulated,
    placed: &'p Placed,
    run: &RunTag,
    storage: &Rc<Memory>,
    seed: u64,
    admissions: &Admissions<'p>,
) -> Result<Plans<'p>, String> {
    let workflow = placed.workflow();
    let listening = tunnel::listening(placed, |_| match provider.backend() {
        Backend::Tunnel { peer, .. } => Some(peer),
        _ => None,
    })?;
    let published = if storage.crashed.get() {
        BTreeMap::new()
    } else {
        tunnel::publish(placed, &listening, |peer, _, _, images| {
            images
                .iter()
                .map(|image| peer.publish_image(image))
                .collect::<Result<_, String>>()
        })?
    };
    let mut companions: BTreeMap<_, _> = published
        .into_iter()
        .map(|(runner, group)| (runner.role(), group))
        .collect();
    let mut plans = Plans::new();
    for (id, sandbox) in workflow.roles() {
        let (service, peer, launch): (&dyn Operations, &dyn Peer, Box<Launch<'p>>) = match provider
            .backend()
        {
            Backend::Local(prepare) => {
                let role =
                    crate::sandbox::provider_role(workflow, id, workflow.capacity().instances(id));
                let image = sandbox.image.as_str().to_owned().into();
                plans.insert(id, Plan::Local(prepare.prepare(run, &role, &image)?));
                continue;
            }
            Backend::Private { service, peer } => {
                (service.operations(), peer, private(service, peer))
            }
            Backend::Tunnel { service, peer } => (
                service.operations(),
                peer,
                tunneled(seed, service, peer, companions.remove(&id)),
            ),
        };
        plans.insert(
            id,
            Plan::Remote(Box::new(Cloud {
                service,
                run: run.clone(),
                host: Host {
                    placed,
                    peer,
                    storage: storage.clone(),
                    admissions: admissions.clone(),
                },
                launch,
            })),
        );
    }
    Ok(plans)
}

fn private<'p>(
    service: &'p dyn command::Service<PrivateDial, (Created, provider::Admits)>,
    peer: &'p dyn PrivatePeer,
) -> Box<Launch<'p>> {
    Box::new(move |host, request, time, which| {
        let dial = PrivateDial {
            gateway: ([10, 1, 1, 1], 1234).into(),
        };
        let job = service.start(request, dial, time)?;
        let waiting = host.admissions.clone();
        Ok(host.drive(job, Purpose::Launch(which), move |result| {
            let (made, check) = result?;
            waiting.register(made, move |id| {
                let (identity, address) = peer.identity(id)?;
                check(&identity, address)
            })
        }))
    })
}

fn tunneled<'p>(
    seed: u64,
    service: &'p dyn command::Service<ListenDials, Listened>,
    peer: &'p dyn TunnelPeer,
    companions: Option<tunnel::WithCompanions<'p>>,
) -> Box<Launch<'p>> {
    Box::new(move |host, request, time, which| {
        let main = grant(seed, request, "main");
        let (dials, registrations) = tunnel::issue(
            (
                Listening {
                    grant: main.clone(),
                },
                main,
            ),
            companions.as_ref(),
            |name| {
                let grant = grant(seed, request, name.as_str());
                let identity = identity(&grant);
                Ok::<_, String>((
                    Relayed {
                        grant: grant.clone(),
                        identity,
                    },
                    grant,
                ))
            },
        )?;
        let job = service.start(request, dials, time)?;
        let waiting = host.admissions.clone();
        Ok(host.drive(job, Purpose::Launch(which), move |result| {
            let made = result?;
            let connections = registrations
                .connect(made.main, made.relay, |grant, endpoint| (endpoint, grant))?;
            waiting.register(made.created, move |id| {
                let (endpoint, grant) = connections.main;
                peer.admit(id, &endpoint, &grant)?;
                for (_, name, (relay, grant)) in connections.companions {
                    peer.relay(id, &relay, &name, &grant, identity(&grant).certificate())?;
                }
                Ok(())
            })
        }))
    })
}

// Only the binding between a simulated key and its pin crosses the peer boundary.
fn identity(grant: &RegistrationGrant) -> TlsIdentity {
    let key = Sha256::digest(grant.bytes());
    TlsIdentity::new(Sha256::digest(key).to_vec(), key.to_vec())
}

fn grant(seed: u64, request: &Create, member: &str) -> RegistrationGrant {
    let digest = Sha256::new_with_prefix(seed.to_le_bytes())
        .chain_update(request.name.as_str())
        .chain_update([0])
        .chain_update(member)
        .finalize();
    let mut bytes = [0; REGISTRATION_GRANT_BYTES];
    bytes.copy_from_slice(&digest[..REGISTRATION_GRANT_BYTES]);
    bytes.into()
}

struct Cloud<'p> {
    service: &'p dyn Operations,
    run: RunTag,
    host: Host<'p>,
    launch: Box<Launch<'p>>,
}

impl<'p> Remote<'p> for Cloud<'p> {
    fn launch(
        &self,
        which: Which,
        request: &Create,
        time: Time,
    ) -> Result<Pending<'p, Created>, String> {
        assert_eq!(which.name(), request.name);
        (self.launch)(&self.host, request, time, which)
    }
}

impl<'p> operation::Operations<'p> for Cloud<'p> {
    fn locate(
        &self,
        run: &RunTag,
        name: &schema::ir::Name,
    ) -> Result<Pending<'p, SandboxId>, String> {
        Ok(self
            .host
            .pending(self.service.locate(run, name), std::convert::identity))
    }

    fn inventory(&self, run: &RunTag, _: Duration) -> Result<Pending<'p, Vec<SandboxId>>, String> {
        Ok(self.host.pending(self.service.list(run), |result| {
            result.map(|entries| entries.into_iter().map(|entry| entry.id).collect())
        }))
    }

    fn confirm(
        &self,
        run: &RunTag,
        id: &SandboxId,
        token: &serde_json::Value,
        _: Duration,
    ) -> Result<Pending<'p, ()>, String> {
        Ok(self.host.pending(
            self.service.confirm(run, id, token)?,
            std::convert::identity,
        ))
    }

    fn console(
        &self,
        run: &RunTag,
        id: &SandboxId,
        _: Duration,
    ) -> Result<Pending<'p, Console>, String> {
        Ok(self
            .host
            .pending(self.service.console(run, id), std::convert::identity))
    }

    fn ended(&self, id: &SandboxId, _: Time) -> Result<Pending<'p, bool>, String> {
        let id = id.clone();
        Ok(self
            .host
            .pending(self.service.list(&self.run), move |result| {
                result.map(|entries| !entries.iter().any(|entry| entry.id == id && !entry.ended))
            }))
    }

    fn delete(&self, run: &RunTag, id: &SandboxId, _: Duration) -> Result<Pending<'p, ()>, String> {
        self.host.admissions.0.borrow_mut().remove(id.as_str());
        let job = self.service.delete(run, std::slice::from_ref(id));
        Ok(self
            .host
            .pending(job, |result| result.map_err(|why| why.to_string())))
    }
}

#[derive(Clone)]
struct Host<'p> {
    placed: &'p Placed,
    peer: &'p dyn Peer,
    storage: Rc<Memory>,
    admissions: Admissions<'p>,
}

impl<'p> Host<'p> {
    fn pending<R: 'p, T: 'p>(
        &self,
        job: command::Pending<'p, R>,
        finish: impl FnOnce(R) -> Result<T, String> + 'p,
    ) -> Pending<'p, T> {
        self.drive(job, Purpose::Other, finish)
    }

    fn drive<R: 'p, T: 'p>(
        &self,
        job: command::Pending<'p, R>,
        purpose: Purpose,
        finish: impl FnOnce(R) -> Result<T, String> + 'p,
    ) -> Pending<'p, T> {
        Pending {
            source: Source::Simulated(Box::new(|_| false)),
            operation: Box::new(Drive {
                host: self.clone(),
                job: Active::new(job, purpose),
                running: None,
                finish: Some(finish),
            }),
        }
    }
}

struct Running {
    ready: Duration,
    by: Duration,
    output: command::Output,
}

struct Drive<'p, R, F> {
    running: Option<Running>,
    host: Host<'p>,
    job: Active<'p, R>,
    finish: Option<F>,
}

impl<R, T, F: FnOnce(R) -> Result<T, String>> Operation<T> for Drive<'_, R, F> {
    fn step(&mut self, input: Input) -> Step<'_, T> {
        // After dispatch, even a cancelled create must install its shutdown timer.
        if matches!(input, Input::Cancel(_)) && self.job.unsent() {
            return Action::Done(Err("the sandbox was stopped before creation".into()));
        }
        let now = input.now();
        if let Some(running) = &self.running
            && now < running.ready
        {
            return Action::Wait(Interest::Read, running.ready);
        }
        if let Some(running) = self.running.take() {
            // The host must observe exit and closed pipes by the deadline.
            let output = if now >= running.by {
                Err(Failure {
                    cause: Cause::TimedOut,
                    message: "the command timed out".into(),
                })
            } else {
                running.output
            };
            self.job.completed(now, output);
        }
        match self.job.advance(now) {
            Some(Next::Run(dispatch)) => {
                let running = dispatch.run(
                    |which| self.host.issue(which),
                    |command, launch| self.host.execute(now, &command, launch),
                );
                match running {
                    Err(error) => Action::Done(Err(error)),
                    Ok(Err(failure)) => {
                        self.job.completed(now, Err(failure));
                        Action::Again
                    }
                    Ok(Ok(running)) => {
                        let ready = running.ready;
                        self.running = Some(running);
                        Action::Wait(Interest::Read, ready)
                    }
                }
            }
            Some(Next::Sleep(at)) => Action::Wait(Interest::Read, at),
            Some(Next::Checkpoint(at)) => Action::Checkpoint(at),
            Some(Next::Done(result)) => {
                let Some(finish) = self.finish.take() else {
                    unreachable!("a job finishes once")
                };
                Action::Done(finish(result))
            }
            None => unreachable!("each simulated command has a scheduled completion"),
        }
    }
}

impl Host<'_> {
    fn issue(&self, which: Which) -> Result<(), String> {
        self.storage
            .launches
            .borrow_mut()
            .issue(which, self.placed, |launch| {
                self.storage.disk.borrow_mut().journal.issue(launch)
            })
    }

    fn execute(
        &self,
        now: Duration,
        command: &command::Command,
        launch: Option<Which>,
    ) -> Result<Running, Failure> {
        let storage = &self.storage;
        if now >= command.by {
            return Err(Failure {
                cause: Cause::Expired,
                message: "the command expired before dispatch".into(),
            });
        }
        if let Some(which) = launch {
            let fail_sync = storage.inject(SimulationFault::FailWithdrawalSync);
            if fail_sync {
                let dir = which.record_dir(self.placed.workflow());
                storage.disk.borrow_mut().fail_removal_sync(dir);
            }
            if fail_sync || storage.inject(SimulationFault::FailSpawn) {
                return Err(Failure {
                    cause: Cause::Unstarted,
                    message: "the command failed to spawn".into(),
                });
            }
            storage.disk.borrow().check_dispatch(which, self.placed);
            storage.observe(Observation::Dispatch(which.name()));
        }
        let reply = self.peer.execute(now, command);
        if launch.is_some() {
            let count = storage.dispatched.get() + 1;
            storage.dispatched.set(count);
            if storage.inject(SimulationFault::CrashAfterDispatch(count)) {
                storage.crashed.set(true);
            }
        }
        let ready = now.saturating_add(reply.delay).min(command.by);
        Ok(Running {
            ready,
            by: command.by,
            output: reply.output,
        })
    }
}
