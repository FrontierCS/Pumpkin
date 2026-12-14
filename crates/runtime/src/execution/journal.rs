use std::time::Duration;

use decision::{Action, Caller, Event, PayloadRef};
use gateway::RefusedOp;

use crate::Entry;
use crate::log::Failure;
use crate::turn::Results;

pub(super) trait Journal {
    fn publish(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    fn store(&mut self, bytes: &[u8], payload: &PayloadRef) -> Result<(), String>;
    fn entry(&mut self, entry: Entry) -> Result<(), String>;
    fn refused(&mut self, caller: Caller, op: &RefusedOp) -> Result<(), String>;
    fn event(
        &mut self,
        at: Duration,
        event: &Event,
        results: &Results,
        actions: &[Action],
        receipt: bool,
    ) -> Result<(), String>;
    fn begin(&mut self);
    fn batch(&mut self) -> (Vec<u8>, bool);
    fn complete(&mut self, result: Result<(), Failure>) -> Result<(), String>;
}

#[cfg(all(target_os = "linux", feature = "live"))]
impl<H: crate::Host> Journal for crate::Runtime<'_, H> {
    fn publish(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        crate::record::publish(self.host, self.dir, &bytes)
    }

    fn store(&mut self, bytes: &[u8], payload: &PayloadRef) -> Result<(), String> {
        self.payloads.store(bytes, payload)
    }
    fn entry(&mut self, entry: Entry) -> Result<(), String> {
        self.log.entry(entry)
    }
    fn refused(&mut self, caller: Caller, op: &RefusedOp) -> Result<(), String> {
        self.log.refused(caller, op)
    }
    fn event(
        &mut self,
        at: Duration,
        event: &Event,
        results: &Results,
        actions: &[Action],
        receipt: bool,
    ) -> Result<(), String> {
        self.log
            .event(self.workflow(), at, event, results, actions, receipt)
    }
    fn begin(&mut self) {
        self.log.begin_batch();
    }
    fn batch(&mut self) -> (Vec<u8>, bool) {
        self.log.finish_batch()
    }
    fn complete(&mut self, result: Result<(), Failure>) -> Result<(), String> {
        self.log.complete(result)
    }
}
