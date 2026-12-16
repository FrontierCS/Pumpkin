//! The simulated host supplies grants, authenticated peers and command timings.

use std::collections::BTreeMap;
use std::time::Duration;

use placement::Placed;
use provider::command::{self, Cause, Failure, Operations};
use provider::operation::Time;
use provider::simulation::{Backend, Peer};
use provider::{Create, SandboxId, SandboxdRef};
use schema::ir::Name;
use schema::sandbox::{
    Listening, PrivateDial, REGISTRATION_GRANT_BYTES, RegistrationGrant, Relayed, TlsIdentity,
};
use schema::workflow::RoleId;
use sha2::{Digest as _, Sha256};

use super::disk::Disk;
use super::{Memory, Observation, SimulationFault, Which, World};
use crate::execution::commands::{Action, Job, Spawn};
use crate::execution::provision::{Advance, Provision, ResultOf};
use crate::sandbox::{Plans, Start, tunnel};

pub(super) type Check<'p> = Box<dyn FnOnce(&SandboxId) -> Result<(), String> + 'p>;

#[derive(Default)]
pub(super) struct Cloud<'p> {
    pub jobs: BTreeMap<u64, Active<'p>>,
    pub spawn_at: Duration,
    pub inspections: BTreeMap<Name, Active<'p>>,
    companions: BTreeMap<RoleId, tunnel::WithCompanions<'p>>,
}

pub(super) struct Remote<'p> {
    pub service: &'p dyn Operations,
    pub peer: &'p dyn Peer,
}

pub(super) struct Active<'p> {
    peer: &'p dyn Peer,
    pub job: Job<'p, Check<'p>>,
    process: Option<Process>,
    pub wake: Duration,
}

impl<'p> Cloud<'p> {
    pub(super) fn submit(
        &mut self,
        peer: &'p dyn Peer,
        job: Job<'p, Check<'p>>,
    ) -> Result<(), String> {
        let active = Active::new(peer, job);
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
        let listening =
            tunnel::listening(self.placed, |on| match self.providers.get(on).backend() {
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
        let workflow = self.placed.workflow();
        for (id, sandbox) in workflow.roles() {
            if let Backend::Local(prepare) = self.backend(id) {
                let role =
                    crate::sandbox::provider_role(workflow, id, workflow.capacity().instances(id));
                let image = sandbox.image.as_str().to_owned().into();
                plans.insert(id, prepare.prepare(&self.run, &role, &image)?);
            }
        }
        self.provision = Provision::new(plans);
        Ok(())
    }

    pub(super) fn backend(&self, role: RoleId) -> Backend<'p> {
        self.providers
            .get(&self.placed.placement(role).provider)
            .backend()
    }

    pub(super) fn remote(&self, role: RoleId) -> Option<Remote<'p>> {
        match self.backend(role) {
            Backend::Local(_) => None,
            Backend::Private { service, peer } => Some(Remote {
                service: service.operations(),
                peer,
            }),
            Backend::Tunnel { service, peer } => Some(Remote {
                service: service.operations(),
                peer,
            }),
        }
    }

    pub(super) fn sandboxd(&self, role: RoleId) -> SandboxdRef {
        match self.backend(role) {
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
        match self.backend(which.role()) {
            Backend::Local(_) => {
                let dial = schema::sandbox::SocketDial {
                    dir: self.sockets.join(request.name.as_str()),
                };
                self.provision
                    .create(id, which, request, dial, Box::new(|_| Ok(())), time)
            }
            Backend::Private { service, peer } => {
                let dial = PrivateDial {
                    gateway: ([10, 1, 1, 1], 1234).into(),
                };
                let job = service.start(request, dial, time)?;
                let job = Job::launch(id, start, job, move |(made, check)| {
                    let admit: Check<'p> = Box::new(move |id| {
                        let (identity, address) = peer.identity(id)?;
                        check(&identity, address)
                    });
                    Ok((made, admit))
                });
                self.cloud.submit(peer, job)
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

                let job = Job::launch(id, start, job, move |made| {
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
                });
                self.cloud.submit(peer, job)
            }
        }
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

enum Process {
    Queued(Spawn),
    Running(Running),
}

struct Running {
    ready: Duration,
    by: Duration,
    output: command::Output,
}

impl Running {
    fn finish(self, now: Duration) -> command::Output {
        // The host must observe exit and closed pipes by the deadline.
        if now >= self.by {
            Err(Failure {
                cause: Cause::TimedOut,
                message: "the command timed out".into(),
            })
        } else {
            self.output
        }
    }
}

fn stop(process: &mut Option<Process>) {
    if let Some(Process::Running(running)) = process {
        running.ready = Duration::ZERO;
        running.output = Err(Failure {
            cause: Cause::Unwatched,
            message: "command cancelled".into(),
        });
    }
}

impl<'p> Active<'p> {
    pub(super) fn new(peer: &'p dyn Peer, job: Job<'p, Check<'p>>) -> Self {
        Self {
            peer,
            job,
            process: None,
            wake: Duration::ZERO,
        }
    }

    pub(super) fn cancel(&mut self) {
        self.job.cancel(|| stop(&mut self.process));
        self.wake = Duration::ZERO;
    }

    pub(super) fn drain(&mut self) -> bool {
        if self.job.start().is_some() {
            self.wake = Duration::ZERO;
        }
        self.job.drain(|| stop(&mut self.process))
    }

    pub(super) fn step(
        &mut self,
        placed: &Placed,
        storage: &Memory,
        disk: &mut Disk,
        inventory: &mut crate::sandbox::Inventory,
        spawn_at: &mut Duration,
    ) -> Option<Advance<Check<'p>>> {
        if self.job.cancelled && self.job.unsent() {
            return Some(Advance::Done(ResultOf::Created(Err(
                "the sandbox was stopped before creation".into(),
            ))));
        }
        let now = storage.clock.now();
        if let Some(Process::Running(running)) = &self.process
            && now < running.ready
        {
            self.wake = running.ready;
            return None;
        }
        let next = match self.process.take() {
            Some(Process::Queued(spawn)) => Some(Action::Run(spawn)),
            running => {
                if let Some(Process::Running(running)) = running {
                    self.job.completed(now, running.finish(now));
                }
                self.job.advance(now, self.job.slot, placed, inventory)
            }
        };
        self.wake = self.job.due().unwrap_or(Duration::MAX);
        let spawn = match next? {
            Action::Run(spawn) => spawn,
            Action::Write(write) => return Some(Advance::Write(write)),
            Action::Done(result) => return Some(Advance::Done(result)),
        };
        // Preparing the command can use up its remaining time.
        let now = storage.clock.now();
        if let Some(fault @ SimulationFault::DelaySpawn(delay)) = storage.fault.get()
            && storage.inject(fault)
        {
            *spawn_at = now.saturating_add(delay);
        }
        let result = match spawn.check(now, self.job.cancelled || storage.interrupted.get()) {
            Err(why) => Err(why),
            Ok(()) if *spawn_at > now => {
                self.wake = (*spawn_at).min(spawn.by());
                self.process = Some(Process::Queued(spawn));
                return None;
            }
            Ok(()) => {
                let launch = spawn.launch();
                let command = spawn.dispatch(inventory);
                execute(storage, disk, placed, self.peer, now, &command, launch)
            }
        };
        match result {
            Ok(running) => {
                self.wake = running.ready;
                self.process = Some(Process::Running(running));
            }
            Err(failure) => {
                self.job.completed(now, Err(failure));
                self.wake = now;
            }
        }
        None
    }
}

fn execute(
    storage: &Memory,
    disk: &mut Disk,
    placed: &Placed,
    peer: &dyn Peer,
    now: Duration,
    command: &command::Command,
    launch: Option<Which>,
) -> Result<Running, Failure> {
    if let Some(which) = launch {
        let fail_sync = storage.inject(SimulationFault::FailWithdrawalSync);
        if fail_sync {
            let dir = which.record_dir(placed.workflow());
            disk.fail_removal_sync(dir);
        }
        if fail_sync || storage.inject(SimulationFault::FailSpawn) {
            return Err(Failure {
                cause: Cause::Unstarted,
                message: "the command failed to spawn".into(),
            });
        }
        disk.check_dispatch(which, placed);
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
