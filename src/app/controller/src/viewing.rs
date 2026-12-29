use std::mem;

use controller_protocol::link::ViewRequest;
use view::{Remote, Unviewed, Viewed};
use voice::{next, say};

use super::Reached;
use super::linking::{Build, Held, Linked, Unlinked};

enum Over {
    Viewed(Viewed),
    Unanswered(Unlinked),
    Unopened(Unlinked),
}

struct Viewing {
    reached: Reached,
    build: Build,
}

pub fn view(client: &config::Client) -> Result<view::Runs, String> {
    let expected = "expected to send it to the controller, to read the runs there";
    let build = Build::of_this(expected)?;
    let mut reached = Reached::reach(client);
    reached.held = Held::Open(reached.opening(&build)?);
    Ok(over(reached, build))
}

pub fn over(reached: Reached, build: Build) -> view::Runs {
    view::Runs::controller(Box::new(Viewing { reached, build }))
}

impl Remote for Viewing {
    fn name(&self) -> &str {
        self.reached.name.as_str()
    }

    fn at(&self) -> next::At {
        self.reached.at()
    }

    fn ask(&mut self, target: &str, deflate: bool) -> Result<Viewed, Unviewed> {
        let over = match self.once(target, deflate) {
            Over::Unanswered(Unlinked::Cut(_)) => self.once(target, deflate),
            over
            @ (Over::Viewed(_) | Over::Unanswered(Unlinked::Failed(_)) | Over::Unopened(_)) => over,
        };
        match over {
            Over::Viewed(viewed) => Ok(viewed),
            // Only a person starts it from here, as the page asks again by itself.
            Over::Unopened(Unlinked::Cut(said)) if self.reached.start.is_some() => {
                Err(Unviewed::Startable(said))
            }
            Over::Unopened(Unlinked::Cut(said)) => Err(Unviewed::Down(said)),
            Over::Unanswered(Unlinked::Cut(said) | Unlinked::Failed(said))
            | Over::Unopened(Unlinked::Failed(said)) => Err(Unviewed::Failed(said)),
        }
    }

    fn start(&mut self) -> Result<String, String> {
        let Reached { name, start, .. } = &self.reached;
        let Some(start) = start else {
            return Err(format!(
                "the configuration names no `start` for controller `{name}`: ask its admin to \
                 start it"
            ));
        };
        say(format_args!(
            "running the `start` of controller `{name}`, as the page asked"
        ));
        super::start(start).map_err(|failure| failure.to_string())
    }
}

impl Viewing {
    fn once(&mut self, target: &str, deflate: bool) -> Over {
        let mut linked = match mem::replace(&mut self.reached.held, Held::Unopened) {
            Held::Open(linked) => linked,
            Held::Unopened | Held::Lost => match Linked::open(&self.reached, &self.build) {
                Ok(linked) => linked,
                Err(unlinked) => return Over::Unopened(unlinked),
            },
        };
        let request = ViewRequest {
            target: target.to_owned(),
            deflate,
            controller: self.reached.name.clone(),
            config: self.reached.config.clone(),
            program: next::program(),
        };
        match linked.ask(&self.reached, request) {
            Ok(Ok(viewed)) => {
                self.reached.held = Held::Open(linked);
                Over::Viewed(viewed)
            }
            Ok(Err(message)) => Over::Unanswered(Unlinked::Failed(format!(
                "controller `{}` refused: {message}",
                self.name()
            ))),
            Err(unlinked) => Over::Unanswered(unlinked),
        }
    }
}
