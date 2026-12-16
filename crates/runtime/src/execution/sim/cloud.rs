//! The simulated host supplies grants, authenticated peers and command timings.

use std::collections::BTreeMap;
use std::time::Duration;

use placement::{ByProvider, Placed};
use provider::command::{self, Cause, Failure};
use provider::operation::Time;
use provider::simulation::{Backend, Peer};
use provider::{Create, RunTag, SandboxId, SandboxdRef, Simulated};
use schema::sandbox::{
    Listening, PrivateDial, REGISTRATION_GRANT_BYTES, RegistrationGrant, Relayed, TlsIdentity,
};
use schema::workflow::RoleId;
use sha2::{Digest as _, Sha256};

use super::disk::Disk;
use super::{Memory, Observation, SimulationFault, Which, World};
use crate::execution::commands::{Job, Spawn};
use crate::execution::provision::{Ended, Provision, Provisioner as _, Turn};
use crate::sandbox::{Control, Controls, Inventory, Start, tunnel};

pub(super) type Check<'p> = Box<dyn FnOnce(&SandboxId) -> Result<(), String> + 'p>;

#[derive(Default)]
pub(super) struct Cloud<'p> {
    /// Running or queued provider commands, by handle.
    processes: BTreeMap<u64, Process>,
    spawn_at: Duration,
    companions: BTreeMap<RoleId, tunnel::WithCompanions<'p>>,
}

pub(super) fn controls<'p>(
    placed: &'p Placed,
    providers: &ByProvider<&'p dyn Simulated>,
    run: &RunTag,
) -> Result<Controls<'p>, String> {
    let workflow = placed.workflow();
    workflow.by_role(|(id, sandbox)| {
        Ok(
            match providers.get(&placed.placement(id).provider).backend() {
                Backend::Local(prepare) => {
                    let role = crate::sandbox::provider_role(
                        workflow,
                        id,
                        workflow.capacity().instances(id),
                    );
                    let image = sandbox.image.as_str().to_owned().into();
                    Control::Local(prepare.prepare(run, &role, &image)?)
                }
                Backend::Private { service, .. } => Control::Remote(service.operations()),
                Backend::Tunnel { service, .. } => Control::Remote(service.operations()),
            },
        )
    })
}

impl<'p> World<'p> {
    pub(super) fn replan(&mut self) -> Result<(), String> {
        let listening =
            tunnel::listening(self.placed, |on| match self.providers.get(on).backend() {
                Backend::Tunnel { peer, .. } => Some(peer),
                _ => None,
            })?;
        self.cloud = Cloud::default();
        if !self.disk.crashed {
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
        let run = self.provision.run.clone();
        let controls = controls(self.placed, &self.providers, &run)?;
        self.provision = Provision::new(self.placed, run, controls, Inventory::default());
        Ok(())
    }

    pub(super) fn backend(&self, role: RoleId) -> Backend<'p> {
        self.providers
            .get(&self.placed.placement(role).provider)
            .backend()
    }

    fn remote(&self, role: RoleId) -> &'p dyn Peer {
        match self.backend(role) {
            Backend::Private { peer, .. } => peer,
            Backend::Tunnel { peer, .. } => peer,
            Backend::Local(_) => unreachable!("a local provider runs no commands"),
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
        request: Create,
        time: Time,
    ) -> Result<(), String> {
        assert_eq!(which.name(), request.name);
        let start = Start::new(which, time.now, time.by);
        match self.backend(which.role()) {
            Backend::Local(_) => {
                self.provision.listeners.open(id, which, request, time.by);
                Ok(())
            }
            Backend::Private { service, peer } => {
                let dial = PrivateDial {
                    gateway: ([10, 1, 1, 1], 1234).into(),
                };
                let job = service.start(&request, dial, time)?;
                let job = Job::launch(id, start, job, move |(made, check)| {
                    let admit: Check<'p> = Box::new(move |id| {
                        let (identity, address) = peer.identity(id)?;
                        check(&identity, address)
                    });
                    Ok((made, admit))
                });
                self.provision.submit(job);
                Ok(())
            }
            Backend::Tunnel { service, peer } => {
                let seed = self.seed;
                let main = grant(seed, &request, "main");
                let (dials, registrations) = tunnel::issue(
                    (
                        Listening {
                            grant: main.clone(),
                        },
                        main,
                    ),
                    self.cloud.companions.get(&which.role()),
                    |name| {
                        let grant = grant(seed, &request, name.as_str());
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
                let job = service.start(&request, dials, time)?;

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
                self.provision.submit(job);
                Ok(())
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

impl<'p> World<'p> {
    /// When a provider command next needs a turn.
    pub(super) fn wake(&self, handle: u64, job: &Job<'p, Check<'p>>) -> Duration {
        match self.cloud.processes.get(&handle) {
            Some(Process::Running(running)) => running.ready,
            Some(Process::Queued(spawn)) => self.cloud.spawn_at.min(spawn.by()),
            None => job.due().unwrap_or(Duration::MAX),
        }
    }

    // A removed command's process has no job left to receive its output.
    pub(super) fn forget_processes(&mut self) {
        let commands = &self.provision.commands;
        self.cloud
            .processes
            .retain(|handle, _| commands.contains_key(handle));
    }

    pub(super) fn stop_process(&mut self, handle: u64) {
        if let Some(Process::Running(running)) = self.cloud.processes.get_mut(&handle) {
            running.ready = Duration::ZERO;
            running.output = Err(Failure {
                cause: Cause::Unwatched,
                message: "command cancelled".into(),
            });
        }
    }

    pub(super) fn step_command(&mut self, handle: u64) -> Result<Option<Ended<Check<'p>>>, String> {
        let spawn = match self.cloud.processes.remove(&handle) {
            Some(Process::Queued(spawn)) => spawn,
            process => {
                if let Some(Process::Running(running)) = process {
                    let now = self.storage.clock.now();
                    self.provision
                        .commands
                        .get_mut(&handle)
                        .ok_or("missing provider command")?
                        .completed(now, running.finish(now));
                }
                match self.advance_command(handle)? {
                    Some(Turn::Spawn(spawn)) => spawn,
                    Some(Turn::Ended(ended)) => return Ok(Some(ended)),
                    None => return Ok(None),
                }
            }
        };
        self.spawn(handle, spawn)?;
        Ok(None)
    }

    fn spawn(&mut self, handle: u64, spawn: Spawn) -> Result<(), String> {
        let storage = self.storage;
        // Preparing the command can use up its remaining time.
        let now = storage.clock.now();
        if let Some(fault @ SimulationFault::DelaySpawn(delay)) = storage.fault.get()
            && storage.inject(fault)
        {
            self.cloud.spawn_at = now.saturating_add(delay);
        }
        let job = &self.provision.commands[&handle];
        let peer = self.remote(job.role);
        let result = match spawn.check(now, job.cancelled || storage.interrupted.get()) {
            Err(why) => Err(why),
            Ok(()) if self.cloud.spawn_at > now => {
                self.cloud.processes.insert(handle, Process::Queued(spawn));
                return Ok(());
            }
            Ok(()) => {
                let launch = spawn.launch();
                let command = spawn.dispatch(&mut self.provision.inventory);
                execute(
                    storage,
                    &mut self.disk,
                    self.placed,
                    peer,
                    now,
                    &command,
                    launch,
                )
            }
        };
        match result {
            Ok(running) => {
                self.cloud
                    .processes
                    .insert(handle, Process::Running(running));
            }
            Err(failure) => self
                .provision
                .commands
                .get_mut(&handle)
                .ok_or("missing provider command")?
                .completed(now, Err(failure)),
        }
        Ok(())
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
        disk.dispatched += 1;
        if storage.inject(SimulationFault::CrashAfterDispatch(disk.dispatched)) {
            disk.crashed = true;
        }
    }
    let ready = now.saturating_add(reply.delay).min(command.by);
    Ok(Running {
        ready,
        by: command.by,
        output: reply.output,
    })
}
