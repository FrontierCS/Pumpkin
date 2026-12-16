use std::time::Duration;

use super::super::{Load, Loaded};
use super::{Io as _, Observation, Ready, SimulationFault, Stopped, World};
use crate::log::{Append, Failure};

pub(super) enum Pending {
    Load(Duration, Load),
    Append(Duration, Append),
    Written(Duration),
    Failed(Ready),
}

impl Pending {
    fn due(&self) -> Duration {
        match self {
            Self::Load(at, _) | Self::Append(at, _) | Self::Written(at) => *at,
            Self::Failed(_) => Duration::ZERO,
        }
    }
}

impl World<'_> {
    pub(super) fn delayed(&self, delay: Duration) -> Result<Duration, String> {
        self.now()
            .checked_add(delay)
            .filter(|at| self.origin.checked_add(*at).is_some())
            .ok_or_else(|| "the record delay overflows the host clock".to_owned())
    }

    pub(super) fn load(&self, load: Load) -> Result<Pending, String> {
        self.storage.observe(Observation::Load {
            id: load.job.0,
            payload: load.payload.clone(),
        });
        let mut at = self.now();
        if let Some(fault @ SimulationFault::DelayLoad(delay)) = self.storage.fault.get()
            && self.storage.inject(fault)
        {
            at = self.delayed(delay)?;
        }
        Ok(Pending::Load(at, load))
    }

    pub(super) fn append(&self, batch: Append) -> Result<Pending, String> {
        self.storage.observe(Observation::Append {
            line: batch.bytes.clone(),
            durable: batch.durable,
        });
        let mut at = self.now();
        if batch.payload.is_some() {
            assert!(batch.durable);
            self.storage.interrupt(SimulationFault::InterruptAppend);
            if let Some(fault @ SimulationFault::DelayPayload(delay)) = self.storage.fault.get()
                && self.storage.inject(fault)
            {
                at = self.delayed(delay)?;
            }
        }
        Ok(Pending::Append(at, batch))
    }

    fn write_batch(&mut self, batch: Append) -> Result<(), Failure> {
        batch.write(&mut self.storage)?;
        self.storage.observe(Observation::Appended);
        Ok(())
    }

    pub(super) fn until_written(&self) -> Option<Duration> {
        let now = self.now();
        let append = self.pending.iter().find_map(|work| match work {
            Pending::Append(at, _) | Pending::Written(at) if *at > now => at.checked_sub(now),
            _ => None,
        });
        let tree = self
            .tree_request
            .as_ref()
            .filter(|task| task.due > now)
            .and_then(|task| task.due.checked_sub(now));
        append.max(tree)
    }

    pub(super) fn finish_append(&mut self) -> Option<Result<(), Failure>> {
        assert_eq!(self.until_written(), None);
        let mut late = None;
        while let Some(work) = self.pending.pop_front() {
            let result = match work {
                Pending::Append(_, batch) => self.write_batch(batch),
                Pending::Written(_) => Ok(()),
                Pending::Load(..) | Pending::Failed(_) => continue,
            };
            assert!(
                late.replace(result).is_none(),
                "only one append can be outstanding"
            );
        }
        late
    }

    fn complete(&mut self, work: Pending) -> Result<Option<Ready>, Stopped> {
        Ok(Some(match work {
            Pending::Load(_, load) => {
                let result = self.storage.load(load.payload);
                self.storage.observe(Observation::Loaded(load.job.0));
                if self.storage.inject(SimulationFault::LoseLoadReply) {
                    return Err("payload reader stopped before replying".to_owned().into());
                }
                Ready::Loaded(Loaded {
                    job: load.job,
                    result,
                })
            }
            Pending::Append(_, batch) => {
                let receipt = batch.payload.is_some();
                let result = self.write_batch(batch);
                if receipt && result.is_ok() {
                    if self.storage.inject(SimulationFault::LoseAppendReply) {
                        return Ok(Some(Ready::Appended(Err(Failure::Lost(
                            "log writer stopped before replying".into(),
                        )))));
                    }
                    if let Some(fault @ SimulationFault::DelayAppendReply(delay)) =
                        self.storage.fault.get()
                        && self.storage.inject(fault)
                    {
                        let at = match self.delayed(delay) {
                            Ok(at) => at,
                            Err(why) => return Ok(Some(Ready::Appended(Err(Failure::Lost(why))))),
                        };
                        self.pending.push_back(Pending::Written(at));
                        return Ok(None);
                    }
                }
                Ready::Appended(result)
            }
            Pending::Written(_) => Ready::Appended(Ok(())),
            Pending::Failed(failed) => failed,
        }))
    }

    pub(super) fn completions(
        &mut self,
        start: u8,
        kind: u8,
        timeout: &mut Duration,
        ready: &mut Vec<Ready>,
    ) -> Result<(), Stopped> {
        let now = self.now();
        if !self.pending.is_empty() && (ready.is_empty() || kind >= 64) {
            let count = self.pending.len();
            let first = usize::from(start) % count;
            if let Some(index) = (first..count)
                .chain(0..first)
                .find(|&i| self.pending[i].due() <= now)
            {
                let work = self
                    .pending
                    .remove(index)
                    .ok_or_else(|| "missing scheduled operation".to_owned())?;
                if let Some(completion) = self.complete(work)? {
                    if kind >= 128 {
                        ready.clear();
                    }
                    ready.insert(0, completion);
                }
            }
        }
        while let Some(Pending::Failed(event)) = self
            .pending
            .pop_front_if(|item| matches!(item, Pending::Failed(_)))
        {
            ready.push(event);
        }
        if ready.is_empty() {
            for pending in &self.pending {
                *timeout = (*timeout).min(pending.due().saturating_sub(now));
            }
        }
        Ok(())
    }
}
