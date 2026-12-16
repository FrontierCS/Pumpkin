//! Keep each admitted tunnel on the same transport that verified the grant.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, ErrorKind, Read as _};
use std::ops::Range;
use std::time::Duration;

use carrier::socket::Poll;
use carrier::tunnel::{Action, Event, Handshake};
use schema::ir::Container;
use stdx::reactor::Interest;
use tls::streams::{Destination, Dns, Streams};

use crate::sandbox::tunnel::Registrations;

pub(super) const TOKENS: Range<u64> =
    (Poll::EXTERNAL.start + (1 << 59))..super::tools::TOKENS.start;

pub(super) struct Tunnels<'a> {
    streams: Streams<'a>,
    slots: BTreeMap<u64, Slot>,
}

struct Member {
    group: Range<u64>,
    container: Container,
    state: Meeting,
}

enum Meeting {
    Dialing(Box<Handshake>),
    Admitted(VecDeque<u8>),
}

enum Slot {
    Joining(Member),
    // The read that completed admission may have taken part of the hello.
    Open(VecDeque<u8>),
    Failed(io::Error),
}

pub(super) enum Arrival {
    Admission(u64, io::Result<()>),
    Socket(u64),
}

impl Slot {
    fn deadline(&self) -> Option<Duration> {
        match self {
            Self::Joining(Member {
                state: Meeting::Dialing(dial),
                ..
            }) => Some(dial.deadline()),
            Self::Open(prefix) if !prefix.is_empty() => Some(Duration::ZERO),
            _ => None,
        }
    }
}

impl<'a> Tunnels<'a> {
    pub(super) fn new(dns: Dns<'a>) -> Self {
        Self {
            streams: Streams::new(TOKENS, dns),
            slots: BTreeMap::new(),
        }
    }

    pub(super) fn start(
        &mut self,
        poll: &mut Poll,
        main: u64,
        dials: Registrations<Handshake>,
        now: Duration,
    ) -> io::Result<()> {
        self.streams.check_resolver()?;
        let end = main
            .checked_add(1 + dials.companions.len() as u64)
            .filter(|&end| end <= TOKENS.end - TOKENS.start)
            .ok_or(ErrorKind::InvalidInput)?;
        let group = main..end;
        if self.slots.range(group.clone()).next().is_some() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let companions = dials.companions.into_iter().map(|(id, name, dial)| {
            (
                main + 1 + id.index() as u64,
                Container::Companion(name),
                dial,
            )
        });
        let first = (main, Container::Main, dials.main);
        for (id, container, mut dial) in std::iter::once(first).chain(companions) {
            if let Err(error) = step(&mut self.streams, poll, id, &mut dial, now, None) {
                self.remove(poll, group.clone())?;
                return Err(failed(&group, &container, error));
            }
            self.slots.insert(
                id,
                Slot::Joining(Member {
                    group: group.clone(),
                    container,
                    state: Meeting::Dialing(Box::new(dial)),
                }),
            );
        }
        Ok(())
    }

    pub(super) fn contains(&self, id: u64) -> bool {
        self.slots.contains_key(&id)
    }

    pub(super) fn cancel(&mut self, poll: &mut Poll, id: u64) -> io::Result<()> {
        let group = match self.slots.get(&id) {
            Some(Slot::Joining(member)) => member.group.clone(),
            Some(_) => id..id + 1,
            None => return Ok(()),
        };
        self.remove(poll, group)
    }

    fn remove(&mut self, poll: &mut Poll, group: Range<u64>) -> io::Result<()> {
        for id in group {
            self.slots.remove(&id);
            self.streams.close(poll, id)?;
        }
        Ok(())
    }

    pub(super) fn retain(&mut self, poll: &mut Poll, keep: &BTreeSet<u64>) -> io::Result<()> {
        for (id, _) in self.slots.extract_if(.., |id, _| !keep.contains(id)) {
            self.streams.close(poll, id)?;
        }
        Ok(())
    }

    fn open(&mut self, id: u64) -> io::Result<&mut VecDeque<u8>> {
        match self.slots.get_mut(&id).ok_or(ErrorKind::NotFound)? {
            Slot::Open(prefix) => Ok(prefix),
            Slot::Failed(error) => Err(io::Error::new(error.kind(), error.to_string())),
            Slot::Joining(_) => Err(ErrorKind::WouldBlock.into()),
        }
    }

    pub(super) fn read(&mut self, id: u64, buf: &mut [u8]) -> io::Result<usize> {
        let prefix = self.open(id)?;
        if prefix.is_empty() {
            self.streams.read(id, buf)
        } else {
            prefix.read(buf)
        }
    }

    pub(super) fn write(&mut self, id: u64, bytes: &[u8]) -> io::Result<usize> {
        self.open(id)?;
        self.streams.write(id, bytes)
    }

    pub(super) fn interest(&mut self, id: u64, interest: Option<Interest>) -> io::Result<()> {
        if matches!(self.slots.get(&id), Some(Slot::Failed(_))) {
            return Ok(());
        }
        self.streams.watch(id, interest)
    }

    pub(super) fn hold(&mut self, id: u64) -> io::Result<()> {
        if let Some(Slot::Open(prefix)) = self.slots.get_mut(&id) {
            prefix.clear();
            self.streams.watch(id, None)?;
        }
        Ok(())
    }

    pub(super) fn prepare(
        &mut self,
        poll: &mut Poll,
        now: Duration,
        timeout: Duration,
    ) -> io::Result<Duration> {
        let timeout = self
            .slots
            .values()
            .filter_map(Slot::deadline)
            .fold(timeout, |wait, at| wait.min(at.saturating_sub(now)));
        self.streams.prepare(poll, now, timeout)
    }

    pub(super) fn advance(
        &mut self,
        poll: &mut Poll,
        now: Duration,
        events: &mut Vec<u64>,
    ) -> io::Result<Vec<Arrival>> {
        let mut ready = self.streams.advance(poll, now, events)?;
        for (&id, slot) in &self.slots {
            if slot.deadline().is_some_and(|at| now >= at) {
                ready.entry(id).or_insert(Ok(()));
            }
        }
        let mut arrivals = Vec::new();
        for (id, result) in ready {
            let Some(slot) = self.slots.get_mut(&id) else {
                // A sibling may have failed in the same batch.
                continue;
            };
            let Slot::Joining(member) = slot else {
                if let Err(error) = result {
                    *slot = Slot::Failed(error);
                }
                arrivals.push(Arrival::Socket(id));
                continue;
            };
            let group = member.group.clone();
            let main = group.start;
            let met = match &mut member.state {
                Meeting::Dialing(dial) => {
                    step(&mut self.streams, poll, id, dial, now, Some(result))
                }
                Meeting::Admitted(_) => result.map(|()| None),
            };
            match met {
                Ok(None) => {}
                Ok(Some(prefix)) => {
                    member.state = Meeting::Admitted(prefix);
                    if self.release(group)? {
                        arrivals.push(Arrival::Admission(main, Ok(())));
                    }
                }
                Err(error) => {
                    let error = failed(&group, &member.container, error);
                    self.remove(poll, group)?;
                    arrivals.push(Arrival::Admission(main, Err(error)));
                }
            }
        }
        Ok(arrivals)
    }

    // An early hello can already be in the TLS buffer. Pause reads until
    // the owner can accept every session in the sandbox.
    fn release(&mut self, group: Range<u64>) -> io::Result<bool> {
        if self.slots.range(group.clone()).any(|(_, slot)| {
            matches!(
                slot,
                Slot::Joining(Member {
                    state: Meeting::Dialing(_),
                    ..
                })
            )
        }) {
            return Ok(false);
        }
        for (&id, slot) in self.slots.range_mut(group) {
            let Slot::Joining(Member {
                state: Meeting::Admitted(prefix),
                ..
            }) = slot
            else {
                unreachable!("all sessions finished admission together")
            };
            *slot = Slot::Open(std::mem::take(prefix));
            self.streams.watch(id, Some(Interest::Read))?;
        }
        Ok(true)
    }
}

fn failed(group: &Range<u64>, container: &Container, error: io::Error) -> io::Error {
    if group.end - group.start == 1 {
        error
    } else {
        io::Error::new(
            error.kind(),
            format!("its container `{container}`: {error}"),
        )
    }
}

fn step(
    streams: &mut Streams<'_>,
    poll: &mut Poll,
    id: u64,
    dial: &mut Handshake,
    now: Duration,
    ready: Option<io::Result<()>>,
) -> io::Result<Option<VecDeque<u8>>> {
    let mut buffer = [0; 16 * 1024];
    let mut input = &[][..];
    let event = match ready {
        None => Event::Poll,
        Some(_) if now >= dial.deadline() => Event::Poll,
        Some(Err(error)) => Event::Failed(error),
        Some(Ok(())) => match dial.step(now, Event::Poll)? {
            Action::Connect { .. } | Action::Secure { .. } => Event::Secured,
            Action::Write(bytes) => streams
                .write(id, bytes)
                .map_or_else(Event::Failed, Event::Written),
            Action::Read => match streams.read(id, &mut buffer) {
                Ok(n) => {
                    input = &buffer[..n];
                    Event::Received(&mut input)
                }
                Err(error) => Event::Failed(error),
            },
            Action::Retry { .. } | Action::Admitted => return Err(ErrorKind::InvalidData.into()),
        },
    };
    let action = dial.step(now, event)?;
    let started = match action {
        Action::Connect {
            endpoint,
            client,
            by,
        } => {
            let destination = Destination {
                host: endpoint.host(),
                port: endpoint.port(),
                client: Some(client),
            };
            streams.open(poll, id, destination, now, by)
        }
        Action::Secure { client, name } => streams.secure(id, client, name),
        Action::Write(_) => return streams.watch(id, Some(Interest::Write)).map(|()| None),
        Action::Read => return streams.watch(id, Some(Interest::Read)).map(|()| None),
        Action::Retry { .. } => return streams.close(poll, id).map(|()| None),
        Action::Admitted => {
            streams.watch(id, None)?;
            return Ok(Some(VecDeque::from(input.to_vec())));
        }
    };
    if let Err(error) = started {
        streams.close(poll, id)?;
        let Action::Retry { .. } = dial.step(now, Event::Failed(error))? else {
            return Err(io::Error::other(
                "a failed connection did not request another dial",
            ));
        };
    }
    Ok(None)
}
