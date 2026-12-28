use std::io;
use std::net::{TcpStream, ToSocketAddrs as _};

use aws::Cli;
use aws::ec2::State;
use aws_host::client::{self, answers, unanswered};
use config::{Find, Interface};
use controller_protocol::link::ViewRequest;
use view::{Remote, Unviewed, Viewed};
use voice::{next, say};

use super::linking::{Build, Linked, Unlinked};
use super::{Address, CONNECT_TIMEOUT, Located, Reached};

enum Over {
    Viewed(Viewed),
    Unanswered(Unlinked),
    Unopened(Unlinked),
}

struct Viewing {
    reached: Reached,
    build: Build,
    located: Located,
    linked: Option<Linked>,
    down: bool,
    cli: Option<Cli>,
}

pub fn view(client: &config::Client) -> Result<view::Runs, String> {
    let expected = "expected to send it to the controller, to read the runs there";
    let build = Build::of_this(expected)?;
    over(Reached::reach(client)?, build)
}

pub fn over(mut reached: Reached, build: Build) -> Result<view::Runs, String> {
    let (linked, found) = match reached.linked.take() {
        Some(linked) => linked,
        None => reached.opening(&build)?,
    };
    Ok(view::Runs::controller(Box::new(Viewing {
        reached,
        build,
        located: found.at,
        linked: Some(linked),
        down: false,
        cli: None,
    })))
}

impl Remote for Viewing {
    fn name(&self) -> &str {
        self.reached.name.as_str()
    }

    fn at(&self) -> next::At {
        self.reached.at()
    }

    fn ask(&mut self, target: &str, deflate: bool) -> Result<Viewed, Unviewed> {
        if self.down {
            match self.answerable() {
                Err(down @ (Unviewed::Stopped | Unviewed::Down(_))) => return Err(down),
                Ok(()) | Err(Unviewed::Failed(_)) => self.down = false,
            }
        }
        let over = match self.once(target, deflate) {
            Over::Unanswered(Unlinked::Cut(_)) => self.once(target, deflate),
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

    fn start(&mut self) -> Result<(), String> {
        let Self { reached, cli, .. } = self;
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
        let (cli, _) = connected(cli, reached)?;
        client::start(cli, id)
    }
}

impl Viewing {
    fn answerable(&mut self) -> Result<(), Unviewed> {
        let Self {
            reached,
            cli,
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
        let (cli, interface) = connected(cli, reached).map_err(Unviewed::Failed)?;
        let state = client::state(cli, instance, interface).map_err(Unviewed::Failed)?;
        let Some((state, address)) = state else {
            return Err(Unviewed::Down(format!(
                "controller `{name}`, {instance}, is no longer there: stop this view and start it \
                 again, which finds the controller anew"
            )));
        };
        let down = match (state, address) {
            (State::Running, None) => client::unaddressed(name, instance, interface),
            (State::Running, Some(address)) => {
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
            (State::Stopped, _) => return Err(Unviewed::Stopped),
            (State::Pending, _) => format!("controller `{name}` is starting"),
            (State::Stopping, _) => {
                format!("controller `{name}` is stopping: start it once it has stopped")
            }
            (State::ShuttingDown | State::Terminated, _) => format!(
                "controller `{name}`, {instance}, is {state}: stop this view and start it again, \
                 which finds the controller anew"
            ),
        };
        Err(Unviewed::Down(down))
    }

    fn once(&mut self, target: &str, deflate: bool) -> Over {
        let mut linked = match self.linked.take() {
            Some(linked) => linked,
            None => match Linked::open(&self.reached, &self.build, &self.located) {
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
            Unlinked::Cut(said) | Unlinked::HostKey(said) | Unlinked::Failed(said) => said,
        }
    }
}

fn connected<'a>(
    cli: &'a mut Option<Cli>,
    reached: &Reached,
) -> Result<(&'a Cli, Interface), String> {
    let Find::Ec2 {
        region, interface, ..
    } = &reached.find
    else {
        return Err(format!(
            "controller `{}` is at the address that the configuration names, which EC2 knows \
             nothing of: remove the workspace's `.pumpkin/controller`, which holds where an EC2 \
             controller was found",
            reached.name
        ));
    };
    let made = match cli {
        Some(made) => made,
        None => cli.insert(Cli::connect(region.clone())?),
    };
    Ok((made, *interface))
}

fn probed(address: &Address) -> io::Result<()> {
    let mut last = None;
    for socket in (address.host(), address.port()).to_socket_addrs()? {
        match TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT) {
            Ok(_) => return Ok(()),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("its host has no address")))
}
