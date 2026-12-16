use std::time::Duration;

use decision::{Action, Event};

use crate::log::{Encoder, Storage};

pub(super) trait Journal {
    fn encoder(&mut self) -> &mut Encoder<impl Storage>;
    fn observe(&mut self, _at: Duration, _event: &Event, _actions: &[Action]) {}
}

#[cfg(all(target_os = "linux", feature = "live"))]
impl<H: crate::Host> Journal for crate::Runtime<'_, H> {
    fn encoder(&mut self) -> &mut Encoder<impl Storage> {
        &mut self.log
    }
}
