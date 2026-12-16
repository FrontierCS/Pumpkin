use std::collections::BTreeSet;
use std::io::Write as _;
use std::time::Duration;

use containerd_provider::Simulated;
use runtime::{SimulationEvent, SimulationSubmission, SimulationTurn};

use super::driver::{Record, Started};
use super::{Batch, Disruption, Job, Overlap, Phase, Scene, builder};

impl<'w> Scene<'w> {
    pub(super) fn poll(
        &mut self,
        mut turn: SimulationTurn<'_, '_>,
        ready: &mut Vec<SimulationSubmission<'w>>,
        batch: &mut Batch,
    ) -> Option<Duration> {
        let now = turn.now;
        for event in std::mem::take(&mut turn.events) {
            let run = match &event {
                SimulationEvent::Lost(run)
                | SimulationEvent::Reaping(run)
                | SimulationEvent::Ended { run, .. } => *run,
            };
            self.jobs[self.order[run]].changed(&turn, event, batch);
        }
        let mut wakes = Vec::new();
        for host in 0..self.builders.len() {
            wakes.extend(self.build(host, now, ready, batch));
        }
        for job in &mut self.jobs {
            if let Phase::Queued(_) = job.phase {
                wakes.push(job.spec.arrival);
                continue;
            }
            if let Phase::Started(ref mut started) = job.phase {
                wakes.extend(started.poll(job.spec, &mut turn, &mut job.clients, batch));
            }
            wakes.extend(job.clients.advance(now, &job.log, &job.phase, batch));
        }
        self.observe_overlap(now);
        let next = wakes.into_iter().min();
        assert!(
            next.is_none_or(|at| at > now),
            "client wake {next:?} at {now:?}"
        );
        next
    }

    fn build(
        &mut self,
        host: usize,
        now: Duration,
        ready: &mut Vec<SimulationSubmission<'w>>,
        batch: &mut Batch,
    ) -> Option<Duration> {
        let builder = &self.builders[host];
        builder.advance(now);
        // A lock released by a later driver can wake an earlier one at the same instant.
        let mut turns = 0;
        loop {
            let mut pending = false;
            for (index, job) in self.jobs.iter_mut().enumerate() {
                if job.spec.host != host || job.spec.arrival > now {
                    continue;
                }
                let Some(result) = job.build(builder, index) else {
                    pending |= matches!(job.phase, Phase::Building(_));
                    continue;
                };
                let placed = match result {
                    Ok(placed) => self.slots.next().unwrap().insert(placed),
                    Err(error) => {
                        let Disruption::Build(failure) = job.spec.fault else {
                            unreachable!("{}: {error}", job.spec.run.as_str());
                        };
                        assert!(error.to_string().contains(failure.reason()), "{error}");
                        writeln!(job.log, "{error}").unwrap();
                        batch.installation.rejected += 1;
                        if failure == builder::Failure::Cancel {
                            job.clients.cancelled(job.spec, batch);
                        }
                        continue;
                    }
                };
                assert!(!matches!(job.spec.fault, Disruption::Build(_)));
                builder.verify(placed);
                job.phase = Phase::Started(Started::new(job.spec, self.order.len(), now, placed));
                self.order.push(index);
                let run = job.spec.start(now, placed, job.bodies);
                batch.record("run submitted", (index, host, now, placed.workflow().ir()));
                ready.push(SimulationSubmission { host, run });
            }
            builder.advance(now);
            for observation in builder.observations() {
                self.observe(host, observation, batch);
            }
            if !pending {
                assert!(builder.due().is_none());
                return None;
            }
            if let Some(at) = builder.due() {
                assert!(at > now);
                return Some(at);
            }
            turns += 1;
            assert!(
                turns <= self.jobs.len() * 3,
                "no build can release the next lock"
            );
        }
    }

    fn observe(&mut self, host: usize, observation: builder::Observation, batch: &mut Batch) {
        let job = &mut self.jobs[observation.driver];
        assert_eq!(job.spec.host, host);
        assert!(observation.at >= job.spec.arrival);
        writeln!(job.log, "{:?} {}", observation.event, observation.digest).unwrap();
        batch.record("image", &observation);
        let cache = &mut self.published[host];
        match observation.event {
            builder::Event::Published => {
                assert!(cache.insert(observation.digest, observation.at).is_none());
            }
            builder::Event::Cached => {
                let age = observation
                    .at
                    .checked_sub(cache[&observation.digest])
                    .unwrap();
                batch.installation.old_cache += u64::from(age > super::RETENTION);
            }
            _ => {}
        }
    }

    fn observe_overlap(&mut self, now: Duration) {
        let mut hosts = BTreeSet::new();
        let mut recovering = false;
        let mut copying = false;
        let mut building = false;
        for job in &self.jobs {
            match &job.phase {
                Phase::Building(_) => building = true,
                Phase::Started(driver) => match &driver.record {
                    Record::Live if driver.at < now => {
                        hosts.insert(job.spec.host);
                    }
                    Record::Reaping(_) => recovering = true,
                    Record::Live | Record::Lost(_) | Record::Ended { .. } => {}
                },
                Phase::Queued(_) | Phase::Rejected => {}
            }
            copying |= job.clients.copying();
        }
        let running = !hosts.is_empty();
        if running && building {
            self.overlaps.insert(Overlap::BuildAndRun);
        }
        if hosts.len() > 1 {
            self.overlaps.insert(Overlap::IndependentHosts);
        }
        if running && copying {
            self.overlaps.insert(Overlap::CopyAndRun);
        }
        if running && recovering {
            self.overlaps.insert(Overlap::ReapAndRun);
        }
        if copying && recovering {
            self.overlaps.insert(Overlap::CopyAndReap);
        }
    }

    pub(super) fn check(&self, local: &[Simulated], batch: &mut Batch) {
        for &overlap in &self.overlaps {
            *batch.installation.overlaps.entry(overlap).or_default() += 1;
        }
        let mut orphaned = vec![BTreeSet::new(); local.len()];
        let final_arrival = self.jobs.last().unwrap().spec.arrival;
        batch.installation.virtual_days += final_arrival.as_secs() / super::DAY.as_secs();
        for job in &self.jobs {
            match &job.phase {
                Phase::Started(Started {
                    record: Record::Ended { files, .. },
                    ..
                }) => {
                    let lost = matches!(job.spec.fault, Disruption::Leave);
                    job.clients.check(&job.log, Some((files, !lost)));
                    if lost {
                        let tag = job.spec.run.as_str();
                        let inventory = crate::record::inventory(files, tag);
                        let old = final_arrival.saturating_sub(job.spec.arrival) > super::RETENTION;
                        batch.installation.old_records += u64::from(
                            old && matches!(job.spec.access, super::Access::Controller(_)),
                        );
                        for receipt in inventory
                            .slots
                            .values()
                            .filter(|r| r.deleted() != Some(true))
                        {
                            let (_, id) = crate::record::assigned(receipt);
                            assert!(orphaned[job.spec.host].insert(id.to_owned()));
                            batch.installation.old_sandboxes += u64::from(old);
                        }
                    }
                }
                Phase::Rejected => job.clients.check(&job.log, None),
                _ => unreachable!("{} still needs a turn", job.spec.run.as_str()),
            }
        }
        for (service, expected) in local.iter().zip(orphaned) {
            let inventory = service.daemon.inventory();
            assert!(inventory.containers.keys().eq(expected.iter()));
            assert!(inventory.tasks.keys().eq(expected.iter()));
            assert!(inventory.snapshots.keys().eq(expected.iter()));
            assert!(inventory.pins.is_empty() && inventory.leases.is_empty());
        }
    }
}

impl<'w> Job<'w> {
    fn build(
        &mut self,
        builder: &'w builder::Builder,
        index: usize,
    ) -> Option<Result<placement::Placed, lang::Problems>> {
        let mut driver = match std::mem::replace(&mut self.phase, Phase::Rejected) {
            Phase::Queued(build) => {
                match builder.submit(index, build.workflow, build.plan, self.spec.jobs) {
                    Ok(driver) => Box::new(driver),
                    Err(error) => return Some(Err(error)),
                }
            }
            Phase::Building(driver) => driver,
            other => {
                self.phase = other;
                return None;
            }
        };
        let result = driver.step().unwrap();
        if result.is_none() {
            self.phase = Phase::Building(driver);
        }
        result
    }

    fn changed(
        &mut self,
        turn: &SimulationTurn<'_, '_>,
        event: SimulationEvent,
        batch: &mut Batch,
    ) {
        let Phase::Started(driver) = &mut self.phase else {
            unreachable!("a run cannot make progress before its images are built");
        };
        match event {
            SimulationEvent::Lost(index) => {
                let files = turn.lost_record(index).unwrap();
                batch.record("lost", (index, turn.now));
                batch.installation.lost += 1;
                driver.lost(files);
            }
            SimulationEvent::Reaping(index) => {
                let Record::Lost(files) = &mut driver.record else {
                    unreachable!("only a released record can be reaped")
                };
                assert!(turn.lost_record(index).is_none());
                batch.record("operator", (index, turn.now));
                driver.record = Record::Reaping(std::mem::take(files));
            }
            SimulationEvent::Ended { result, .. } => {
                if matches!(driver.record, Record::Reaping(_)) {
                    self.clients.wait_again(turn.now);
                }
                driver.end(self.spec, turn.now, *result.unwrap(), batch);
                if matches!(
                    self.spec.fault,
                    Disruption::Cancel | Disruption::PauseAndCancel
                ) {
                    self.clients.cancelled(self.spec, batch);
                }
            }
        }
    }
}
