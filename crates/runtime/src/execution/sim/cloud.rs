//! The simulated host supplies grants, authenticated peers and command timings.

use std::collections::BTreeMap;
use std::time::Duration;

use placement::Placed;
use provider::command::{self, Cause, Failure, Operations};
use provider::operation::Time;
use provider::simulation::{Backend, Peer};
use provider::{Create, SandboxId, SandboxdRef};
use schema::sandbox::{
    Listening, PrivateDial, REGISTRATION_GRANT_BYTES, RegistrationGrant, Relayed, TlsIdentity,
};
use schema::workflow::RoleId;
use sha2::{Digest as _, Sha256};

use super::{Claim, Memory, Observation, SimulationFault, Which, World};
use crate::execution::commands::{Job, Next};
use crate::execution::provision::{Provision, ResultOf};
use crate::sandbox::{Inventory, Plans, Start, tunnel};

pub(super) type Check<'p> = Box<dyn FnOnce(&SandboxId) -> Result<(), String> + 'p>;

#[derive(Default)]
pub(super) struct Cloud<'p> {
    pub jobs: BTreeMap<u64, Active<'p>>,
    pub inspection: Option<Active<'p>>,
    companions: BTreeMap<RoleId, tunnel::WithCompanions<'p>>,
}

pub(super) struct Active<'p> {
    pub job: Job<'p, Check<'p>>,
    running: Option<Running>,
    pub wake: Duration,
}

impl<'p> Cloud<'p> {
    pub(super) fn submit(&mut self, job: Job<'p, Check<'p>>) -> Result<(), String> {
        let active = Active {
            job,
            running: None,
            wake: Duration::ZERO,
        };
        if active.job.inspecting() {
            assert!(self.inspection.replace(active).is_none());
            return Ok(());
        }
        let std::collections::btree_map::Entry::Vacant(slot) = self.jobs.entry(active.job.slot)
        else {
            return Err("the sandbox already has a pending provider operation".into());
        };
        slot.insert(active);
        Ok(())
    }
}

impl<'p> World<'p> {
    pub(super) fn replan(&mut self) -> Result<(), String> {
        let listening = tunnel::listening(self.placed, |_| match self.provider.backend() {
            Backend::Tunnel { peer, .. } => Some(peer),
            _ => None,
        })?;
        self.cloud = Cloud::default();
        if !self.restarted() {
            let published = tunnel::publish(self.placed, &listening, |peer, _, _, images| {
                images
                    .iter()
                    .map(|image| peer.publish_image(image))
                    .collect::<Result<_, String>>()
            })?;
            self.cloud.companions = published
                .into_iter()
                .map(|(runner, group)| (runner.role(), group))
                .collect();
        }
        let mut plans = Plans::new();
        if let Backend::Local(prepare) = self.provider.backend() {
            let workflow = self.placed.workflow();
            for (id, sandbox) in workflow.roles() {
                let role =
                    crate::sandbox::provider_role(workflow, id, workflow.capacity().instances(id));
                let image = sandbox.image.as_str().to_owned().into();
                plans.insert(id, prepare.prepare(&self.run, &role, &image)?);
            }
        }
        self.provision = Provision::new(plans, self.placed);
        Ok(())
    }

    pub(super) fn service(&self) -> Option<&'p dyn Operations> {
        match self.provider.backend() {
            Backend::Local(_) => None,
            Backend::Private { service, .. } => Some(service.operations()),
            Backend::Tunnel { service, .. } => Some(service.operations()),
        }
    }

    pub(super) fn sandboxd(&self) -> SandboxdRef {
        match self.provider.backend() {
            Backend::Local(_) => "/bin/sandboxd".to_owned().into(),
            Backend::Private { peer, .. } => peer.sandboxd(),
            Backend::Tunnel { peer, .. } => peer.sandboxd(),
        }
    }

    pub(super) fn launch(
        &mut self,
        id: u64,
        which: Which,
        request: &Create,
        time: Time,
    ) -> Result<(), String> {
        assert_eq!(which.name(), request.name);
        let start = Start::new(which, time.now, time.by);
        let job: Job<'p, Check<'p>> = match self.provider.backend() {
            Backend::Local(_) => {
                let dial = schema::sandbox::SocketDial {
                    dir: self.sockets.join(request.name.as_str()),
                };
                return self
                    .provision
                    .create(id, which, request, dial, Box::new(|_| Ok(())), time);
            }
            Backend::Private { service, peer } => {
                let dial = PrivateDial {
                    gateway: ([10, 1, 1, 1], 1234).into(),
                };
                let job = service.start(request, dial, time)?;
                Job::launch(id, start, job, move |(made, check)| {
                    let admit: Check<'p> = Box::new(move |id| {
                        let (identity, address) = peer.identity(id)?;
                        check(&identity, address)
                    });
                    Ok((made, admit))
                })
            }
            Backend::Tunnel { service, peer } => {
                let seed = self.seed;
                let main = grant(seed, request, "main");
                let (dials, registrations) = tunnel::issue(
                    (
                        Listening {
                            grant: main.clone(),
                        },
                        main,
                    ),
                    self.cloud.companions.get(&which.role()),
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

                Job::launch(id, start, job, move |made| {
                    let connections =
                        registrations
                            .connect(made.main, made.relay, |grant, endpoint| (endpoint, grant))?;
                    let admit: Check<'p> = Box::new(move |id| {
                        let (endpoint, grant) = connections.main;
                        peer.admit(id, &endpoint, &grant)?;
                        for (_, name, (relay, grant)) in connections.companions {
                            peer.relay(id, &relay, &name, &grant, identity(&grant).certificate())?;
                        }
                        Ok(())
                    });
                    Ok((made.created, admit))
                })
            }
        };
        self.cloud.submit(job)
    }
}

// Only the binding between a simulated key and its pin crosses the peer boundary.
fn identity(grant: &RegistrationGrant) -> TlsIdentity {
    let key = Sha256::digest(grant.bytes());
    TlsIdentity::new(Sha256::digest(key).to_vec(), key.to_vec())
}

fn grant(seed: u64, request: &Create, member: &str) -> RegistrationGrant {
    let digest = Sha256::new_with_prefix(seed.to_le_bytes())
        .chain_update(request.run.as_str())
        .chain_update([0])
        .chain_update(request.name.as_str())
        .chain_update([0])
        .chain_update(member)
        .finalize();
    let mut bytes = [0; REGISTRATION_GRANT_BYTES];
    bytes.copy_from_slice(&digest[..REGISTRATION_GRANT_BYTES]);
    bytes.into()
}

struct Running {
    ready: Duration,
    by: Duration,
    output: command::Output,
}

fn stop(running: &mut Option<Running>) {
    if let Some(running) = running {
        running.ready = Duration::ZERO;
        running.output = Err(Failure {
            cause: Cause::Unwatched,
            message: "command cancelled".into(),
        });
    }
}

impl<'p> Active<'p> {
    pub(super) fn cancel(&mut self) {
        self.job.cancel(|| stop(&mut self.running));
        self.wake = Duration::ZERO;
    }

    pub(super) fn drain(&mut self) -> bool {
        if self.job.start().is_some() {
            self.wake = Duration::ZERO;
        }
        self.job.drain(|| stop(&mut self.running))
    }

    pub(super) fn step(
        &mut self,
        placed: &Placed,
        storage: &Memory,
        provider: &dyn provider::Simulated,
        launches: &mut Inventory,
        checkpoint: impl FnOnce(
            &mut Inventory,
            Which,
            &mut Option<Claim>,
            provider::Checkpoint<'_>,
        ) -> Result<(), String>,
    ) -> Result<Option<ResultOf<Check<'p>>>, String> {
        let peer: &dyn Peer = match provider.backend() {
            Backend::Private { peer, .. } => peer,
            Backend::Tunnel { peer, .. } => peer,
            Backend::Local(_) => return Err("unexpected cloud job".into()),
        };
        if self.job.cancelled && self.job.unsent() {
            return Ok(Some(ResultOf::Created(Err(
                "the sandbox was stopped before creation".into(),
            ))));
        }
        let now = storage.clock.now();
        if let Some(running) = &self.running
            && now < running.ready
        {
            self.wake = running.ready;
            return Ok(None);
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

        let next = self.job.advance(now, |which| {
            launches.issue(which, placed, |launch| {
                storage.disk.borrow_mut().journal.issue(launch)
            })
        });
        // Preparing the command can use up its remaining time.
        let now = storage.clock.now();
        self.wake = self.job.due().unwrap_or(now);
        match next {
            Some(Next::Run(command, launch)) => {
                match execute(storage, placed, peer, now, &command, launch) {
                    Ok(running) => {
                        self.wake = running.ready;
                        self.running = Some(running);
                    }
                    Err(failure) => self.job.completed(now, Err(failure)),
                }
            }
            Some(Next::Checkpoint(at)) => self.job.checkpoint(at, |which, claim, at| {
                checkpoint(launches, which, claim, at)
            })?,
            Some(Next::Done(result)) => return Ok(Some(result)),
            None => {}
        }
        Ok(None)
    }
}

fn execute(
    storage: &Memory,
    placed: &Placed,
    peer: &dyn Peer,
    now: Duration,
    command: &command::Command,
    launch: Option<Which>,
) -> Result<Running, Failure> {
    if now >= command.by {
        return Err(Failure {
            cause: Cause::Expired,
            message: "the command expired before dispatch".into(),
        });
    }
    if let Some(which) = launch {
        let fail_sync = storage.inject(SimulationFault::FailWithdrawalSync);
        if fail_sync {
            let dir = which.record_dir(placed.workflow());
            storage.disk.borrow_mut().fail_removal_sync(dir);
        }
        if fail_sync || storage.inject(SimulationFault::FailSpawn) {
            return Err(Failure {
                cause: Cause::Unstarted,
                message: "the command failed to spawn".into(),
            });
        }
        storage.disk.borrow().check_dispatch(which, placed);
        storage.observe(Observation::Dispatch(which.name()));
    }
    let reply = peer.execute(now, command);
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
