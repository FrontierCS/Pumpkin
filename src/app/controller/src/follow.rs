use std::io::{self, Write as _};

pub use controller_link::follow::Finished;
use controller_link::follow::{Follower, Output};
use controller_protocol::link::Ask;
use provider::RunTag;
use stdx::terminal::Relay;

use super::Reached;
use super::linking::Build;

pub fn job(reached: &mut Reached, build: &Build, id: &RunTag) -> Result<Finished, String> {
    let mut follower = Follower::default();
    let mut relay = Relay::new(io::stderr());
    let what = format!("following job {id}");
    reached
        .carrying_on(build, &what, |reached, linked, _, progress| {
            // Showing the log is best effort, as `say` is.
            let show = |output: Output<'_>| match output {
                Output::Logged(bytes) => {
                    let _ = relay.write_all(bytes);
                }
                Output::EndLine => {
                    let _ = relay.end_line();
                }
                Output::Said(message) => voice::say(message),
            };
            let read = linked.stream(reached, |link| {
                follower.request(|log_from_bytes, after_cut| {
                    let ask = Ask::Follow {
                        id: id.clone(),
                        log_from_bytes,
                        after_cut,
                    };
                    link.send(&ask, &[])
                })?;
                link.read_follow(&mut follower, show, progress)
            });
            let _ = relay.end_line();
            read
        })?
        .map_err(|message| format!("controller `{}` refused: {message}", reached.name))
}
