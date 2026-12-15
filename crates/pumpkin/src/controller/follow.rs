//! Following a job across links. Only whole frames advance the log offset, and milestones that
//! the next link reads again from the run's record are shown once.

use std::collections::BTreeSet;
use std::io::{self, Stderr, Write as _};

use controller_link::stream::Unanswered;
use stdx::terminal::Relay;

use super::Reached;
use super::linking::Build;
use crate::link::{Ask, Followed, Link};

pub(super) enum Finished {
    Ran { writer: Option<String> },
    Unstarted,
}

pub(super) fn job(reached: &mut Reached, build: &Build, id: &str) -> Result<Finished, String> {
    let mut shown = Shown {
        log_bytes: 0,
        asked: false,
        relay: Relay::new(io::stderr()),
        said: BTreeSet::new(),
    };
    let what = format!("following job {id}");
    reached
        .carrying_on(build, &what, |reached, linked, _, progress| {
            let read = linked.stream(reached, |link| shown.read(link, id, progress));
            shown.end_line();
            read
        })?
        .map_err(|message| format!("controller `{}` refused: {message}", reached.name))
}

struct Shown {
    log_bytes: u64,
    asked: bool,
    relay: Relay<Stderr>,
    said: BTreeSet<String>,
}

impl Shown {
    fn read(
        &mut self,
        link: &mut Link,
        id: &str,
        progress: &mut dyn FnMut(),
    ) -> Result<Result<Finished, String>, Unanswered> {
        link.send(
            &Ask::Follow {
                id: id.to_owned(),
                log_from_bytes: self.log_bytes,
                after_cut: self.asked,
            },
            &[],
        )?;
        self.asked = true;
        loop {
            let (item, body) = match link.item::<Followed>()? {
                Ok(frame) => frame,
                Err(message) => return Ok(Err(message)),
            };
            if !matches!(item, Followed::Logged) {
                self.end_line();
                if !body.is_empty() {
                    return Err(Unanswered::Failed(
                        "a follow frame other than logged has a body".to_owned(),
                    ));
                }
            }
            let end = match item {
                Followed::Logged => {
                    if body.is_empty() {
                        return Err(Unanswered::Failed("a logged frame has no bytes".to_owned()));
                    }
                    // Showing the log is best effort, as `say` is.
                    let _ = self.relay.write_all(&body);
                    self.log_bytes += body.len() as u64;
                    progress();
                    continue;
                }
                Followed::Said { body_bytes } => {
                    let bytes = link.body(body_bytes)?;
                    let message = String::from_utf8(bytes).map_err(|error| {
                        Unanswered::Failed(format!("its milestone isn't UTF-8: {error}"))
                    })?;
                    if !self.said.contains(&message) {
                        crate::say(&message);
                        self.said.insert(message);
                        progress();
                    }
                    continue;
                }
                Followed::Ran { writer } => Finished::Ran { writer },
                Followed::Unstarted => Finished::Unstarted,
            };
            return Ok(Ok(end));
        }
    }

    fn end_line(&mut self) {
        let _ = self.relay.end_line();
    }
}
