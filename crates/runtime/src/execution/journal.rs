use std::time::Duration;

use decision::{Action, Event, PayloadRef};

use crate::log::{Encoder, Storage};

pub(super) trait Journal {
    fn encoder(&mut self) -> &mut Encoder<impl Storage>;
    fn publish(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    fn store(&mut self, bytes: Vec<u8>, payload: &PayloadRef) -> Result<(), String>;
    fn observe(&mut self, _at: Duration, _event: &Event, _actions: &[Action]) {}
}

#[cfg(all(target_os = "linux", feature = "live"))]
impl<H: crate::Host> Journal for crate::Runtime<'_, H> {
    fn encoder(&mut self) -> &mut Encoder<impl Storage> {
        &mut self.log
    }

    fn publish(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        crate::record::publish(self.host, self.dir, &bytes)
    }

    fn store(&mut self, bytes: Vec<u8>, payload: &PayloadRef) -> Result<(), String> {
        self.payloads.store(&bytes, payload)
    }
}
