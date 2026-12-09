//! The view's requests for the runs' data, asked of the controller's `serve` over a link
//! ([`Viewing`]), which is opened when a request needs it and kept between requests. What it
//! asks, and how it is answered, is the view's ([`crate::view`]).
//!
//! It never starts a stopped controller on its own, as the page asks every few seconds, which
//! would otherwise start it again and again, and pay for it, with no one reading: once a link
//! can't be opened, it asks EC2 whether the controller runs, and while it is stopped or on its
//! way to running or to being stopped, or its `sshd` doesn't answer, each request asks EC2 and
//! that `sshd` again in place of opening a link; the controller starts only when
//! [`Viewing::start`] is called. A controller at the address that the configuration names is
//! never stopped, and only its `sshd` is asked. A request opens a link with one attempt, as the
//! page asks again after a pause of its own, and the view answers no other request while one
//! waits.

use std::io;
use std::net::{TcpStream, ToSocketAddrs as _};

use ::aws::Client;
use ::aws::ec2::InstanceState;

use super::aws::{self, answers, unanswered};
use super::linking::{Build, Linked, Unlinked};
use super::{Address, CONNECT_TIMEOUT, Located, Name, Reached};
use crate::config::{Find, Interface};
use crate::link::{ViewRequest, Viewed};
use crate::{config, say};

/// Why the view on the controller gave no reply.
pub(crate) enum Unviewed {
    /// The controller is stopped, as EC2 says, so that a start would end that. Only an EC2
    /// controller is.
    Stopped,
    /// The controller can't answer now, as EC2 or a probe of its `sshd` says: why.
    Down(String),
    /// Why, with what was being done.
    Failed(String),
}

/// What one request over one link came to.
enum Over {
    Viewed(Viewed),
    /// The link gave no reply.
    Unanswered(Unlinked),
    /// No link could be opened.
    Unopened(Unlinked),
}

/// The channel to the view on a controller, opened when a request needs it.
pub(crate) struct Viewing {
    reached: Reached,
    build: Build,
    located: Located,
    linked: Option<Linked>,
    /// Whether the controller couldn't answer at the last request, so that the next asks EC2 and
    /// its `sshd` first rather than wait out a connection to an instance that doesn't run.
    down: bool,
    /// Connected at the first call to EC2.
    client: Option<Client>,
}

impl Viewing {
    /// Reaches the controller that `client` names ([`Reached::reach`]), which starts it if it is
    /// stopped.
    pub(crate) fn reach(client: &config::Client) -> Result<Self, String> {
        let expected = "expected to send it to the controller, to read the runs there";
        let build = Build::of_this(expected)?;
        let reached = Reached::reach(&client.controller)?;
        let (linked, found) = reached.opening(&build)?;
        Ok(Self {
            reached,
            build,
            located: found.at,
            linked: Some(linked),
            down: false,
            client: None,
        })
    }

    pub(crate) fn name(&self) -> &Name {
        &self.reached.name
    }

    /// The reply to a `GET` of `target`, deflated if `deflate` and that is shorter, over the link,
    /// which is opened if need be, and once more over another if the link ended before the reply
    /// was whole, as an idle one does.
    ///
    /// # Errors
    ///
    /// [`Unviewed::Stopped`] or [`Unviewed::Down`] while the controller can't answer, as they
    /// say; else [`Unviewed::Failed`] if a link can't be opened, or the `serve` gives no reply but
    /// by the link's end, or the link opened anew ends too.
    pub(crate) fn ask(&mut self, target: &str, deflate: bool) -> Result<Viewed, Unviewed> {
        if self.down {
            // An EC2 that can't be asked says nothing of the controller, which a link may reach.
            match self.answerable() {
                Err(down @ (Unviewed::Stopped | Unviewed::Down(_))) => return Err(down),
                Ok(()) | Err(Unviewed::Failed(_)) => self.down = false,
            }
        }
        // What it asks for only reads, so it is safe to ask again.
        let over = match self.once(target, deflate) {
            Over::Unanswered(Unlinked::Cut { .. }) => self.once(target, deflate),
            over @ (Over::Viewed(_)
            | Over::Unanswered(Unlinked::HostKey(_) | Unlinked::Failed(_))
            | Over::Unopened(_)) => over,
        };
        let unopened = match over {
            Over::Viewed(viewed) => return Ok(viewed),
            Over::Unanswered(unlinked) => return Err(Unviewed::Failed(Self::failed(unlinked))),
            Over::Unopened(unlinked) => Self::failed(unlinked),
        };
        Err(match self.answerable() {
            Ok(()) => Unviewed::Failed(unopened),
            Err(Unviewed::Failed(error)) => Unviewed::Failed(format!(
                "{unopened}; asking EC2 whether it runs failed too: {error}"
            )),
            Err(down @ (Unviewed::Stopped | Unviewed::Down(_))) => {
                self.down = true;
                down
            }
        })
    }

    /// Starts the controller's instance, as `start-instances` does, and says so; a request then
    /// finds when it answers.
    ///
    /// # Errors
    ///
    /// Fails if EC2 refuses, as when the instance is stopping, or the controller is at the
    /// address that the configuration names, which has no instance to start.
    pub(crate) fn start(&mut self) -> Result<(), String> {
        let Self {
            reached, client, ..
        } = self;
        let Located::Ec2 { instance: id, .. } = &self.located else {
            return Err(format!(
                "controller `{}` is at the address that the configuration names, which no client \
                 starts: ask its admin to start it",
                reached.name
            ));
        };
        say(format_args!(
            "starting controller `{}`, {id}, as the page asked",
            reached.name
        ));
        let (client, _) = connected(client, reached)?;
        aws::start(client, id)
    }

    /// Whether the controller runs, as EC2 says, and its `sshd` answers at its address that
    /// the configuration names, which becomes where it is found.
    fn answerable(&mut self) -> Result<(), Unviewed> {
        let Self {
            reached,
            client,
            located,
            linked,
            ..
        } = self;
        let name = &reached.name;
        let (instance, found) = match located {
            Located::Ec2 { instance, address } => (instance, address),
            Located::Address(address) => {
                return probed(address).map_err(|error| {
                    Unviewed::Down(format!(
                        "controller `{name}`'s `sshd` doesn't answer at {address}: {error}: ask \
                         its admin whether it runs"
                    ))
                });
            }
        };
        let (client, interface) = connected(client, reached).map_err(Unviewed::Failed)?;
        let (state, address) =
            aws::state(client, name, instance, interface).map_err(Unviewed::Failed)?;
        let down = match (state, address) {
            (InstanceState::Running, None) => aws::unaddressed(name, instance, interface),
            (InstanceState::Running, Some(address)) => {
                // A public address changes at each start, so one started since is elsewhere.
                if address != *found {
                    *found = address;
                    *linked = None;
                }
                match answers(address) {
                    Ok(()) => return Ok(()),
                    Err(error) => format!(
                        "controller `{name}` runs, but its `sshd` doesn't answer at {address}: \
                         {error}: one just started answers within a minute; past that, {}",
                        unanswered(&error, interface)
                    ),
                }
            }
            (InstanceState::Stopped, _) => return Err(Unviewed::Stopped),
            (InstanceState::Pending, _) => format!("controller `{name}` is starting"),
            (InstanceState::Stopping, _) => {
                format!("controller `{name}` is stopping: start it once it has stopped")
            }
            // As when it was terminated, and another made in its place, which `reach` finds.
            (state @ (InstanceState::ShuttingDown | InstanceState::Terminated), _) => {
                return Err(Unviewed::Failed(format!(
                    "controller `{name}`, {instance}, is {state}: stop this view and start it \
                     again, which finds the controller anew"
                )));
            }
        };
        Err(Unviewed::Down(down))
    }

    /// The reply over the link, opened if need be, but never again over another.
    fn once(&mut self, target: &str, deflate: bool) -> Over {
        let mut linked = match self.linked.take() {
            Some(linked) => linked,
            // Once, as the page asks again after a pause, which lets the view answer others.
            None => match Linked::open(&self.reached, &self.build, &self.located) {
                Ok(linked) => linked,
                Err(unlinked) => return Over::Unopened(unlinked),
            },
        };
        // What is left of the exchange would be read as the next one's, so a link that fails is
        // dropped, which ends its `ssh`.
        let request = ViewRequest {
            target: target.to_owned(),
            deflate,
            controller: self.reached.name.clone(),
        };
        match linked.ask(&self.reached, request) {
            Ok(Ok(viewed)) => {
                self.linked = Some(linked);
                Over::Viewed(viewed)
            }
            Ok(Err(message)) => Over::Unanswered(Unlinked::Failed(format!(
                "controller `{}` refused: {message}",
                self.name()
            ))),
            Err(unlinked) => Over::Unanswered(unlinked),
        }
    }

    fn failed(unlinked: Unlinked) -> String {
        match unlinked {
            Unlinked::Cut { said, .. } | Unlinked::HostKey(said) | Unlinked::Failed(said) => said,
        }
    }
}

/// The connection to EC2 in the controller's region, made at its first use, and the controller's
/// address that the configuration names.
fn connected<'a>(
    client: &'a mut Option<Client>,
    reached: &Reached,
) -> Result<(&'a Client, Interface), String> {
    let Find::Ec2 { region, interface } = &reached.find else {
        return Err(format!(
            "controller `{}` is at the address that the configuration names, which EC2 knows \
             nothing of: remove the workspace's `.pumpkin/controller`, which holds where an EC2 \
             controller was found",
            reached.name
        ));
    };
    let made = match client {
        Some(made) => made,
        None => client.insert(Client::connect(region.clone())?),
    };
    Ok((made, *interface))
}

/// Whether a connection to `address` opens within `CONNECT_TIMEOUT`, as `ssh` waits for one, to
/// the first of its host's addresses that takes one, or why not.
fn probed(address: &Address) -> io::Result<()> {
    let mut last = None;
    for socket in (address.host.as_str(), address.port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT) {
            Ok(_) => return Ok(()),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("its host has no address")))
}
