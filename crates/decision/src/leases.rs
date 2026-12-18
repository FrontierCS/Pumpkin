//! The leases a run has opened, and what each holder has used of them.
//!
//! A session's limits count per holder, so each call of a target starts with its sessions' limits
//! whole. A lease's time counts from when its runner is ready, so the time a runner takes to
//! start costs its holder nothing.
//!
//! What a holder has used of a grant is counted from its leases when asked and never kept apart,
//! so the two can't disagree.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::mem;
use core::ops::{Index, IndexMut};
use core::time::Duration;

use schema::sandbox::op::{CommandEnd, TransferEnd};
use schema::workflow::SessionId;

use super::{Action, Caller, Core, LeaseId};

#[derive(Debug, Default)]
pub(super) struct Leases(Vec<Lease>);

#[derive(Debug)]
pub(super) struct Lease {
    /// Who opened it, and alone may use it.
    pub(super) holder: Caller,
    pub(super) grant: SessionId,
    /// Since the run started.
    pub(super) opened: Duration,
    /// How long it lasts from when its runner is ready.
    pub(super) life: Duration,
    /// Which one it is among its holder's leases of the grant that have not ended, below the
    /// grant's `instances` ([`Leases::open`]).
    pub(super) instance: u32,
    pub(super) state: State,
    /// The commands and transfers accepted, even if one fails to start; they share one numbering.
    pub(super) commands: u64,
    pub(super) last: Option<Work>,
    /// The time it was busy before the work that runs began.
    busy: Duration,
    /// Since when the work that runs has run, until it ends or the lease is closed.
    working: Option<Duration>,
}

#[derive(Debug)]
pub(super) enum State {
    /// Opened; its runner has not started, and no time counts.
    Starting,
    /// Its runner has been ready since `since`, and its time counts.
    Ready { since: Duration },
    /// Closed by the core, for `end`; its runner is being destroyed, and it still holds its
    /// instance. `used` is the time it counted.
    Closing { used: Duration, end: End },
    /// Its runner is gone.
    Ended { used: Duration, end: End },
}

#[derive(Debug)]
pub(super) enum End {
    /// The holder closed it, or the core did as the holder's work ended.
    Closed,
    /// Its own life or its grant's cumulative time ran out.
    Expired,
    /// Its runner failed to start or to run, for the runtime's reason.
    Failed(String),
}

#[derive(Debug)]
/// A command or a transfer of a lease, numbered from 0 among them, with its end once the
/// runtime reports it.
pub(super) enum Work {
    Command {
        number: u64,
        ended: Option<(CommandEnd, String, String)>,
    },
    Transfer {
        number: u64,
        ended: Option<TransferEnd>,
    },
}

#[derive(Clone, Copy, Debug, Default)]
/// What a holder's leases of one grant have used.
pub(super) struct Usage {
    /// The leases that have not ended, those closing included, which still hold their instances.
    pub(super) open: u32,
    pub(super) closing: u32,
    /// Of those open, the ones whose time counts.
    pub(super) ready: u32,
    /// The time counted, the ended leases' included.
    pub(super) used: Duration,
    /// The commands and transfers accepted, the ended leases' included.
    pub(super) commands: u64,
}

impl Usage {
    fn add(&mut self, lease: &Lease, now: Duration) {
        match lease.state {
            State::Starting => self.open += 1,
            State::Closing { .. } => {
                self.open += 1;
                self.closing += 1;
            }
            State::Ready { .. } => {
                self.open += 1;
                self.ready += 1;
            }
            State::Ended { .. } => {}
        }
        self.used += lease.state.used(now);
        self.commands += lease.commands;
    }
}

impl State {
    pub(super) fn ready(&mut self, at: Duration) {
        if let Self::Starting = self {
            *self = Self::Ready { since: at };
        }
    }

    /// Closes it with `end` and returns whether it did: one closing or ended keeps its end.
    pub(super) fn close(&mut self, at: Duration, end: End) -> bool {
        let used = match *self {
            Self::Starting => Duration::ZERO,
            Self::Ready { since } => at.saturating_sub(since),
            Self::Closing { .. } | Self::Ended { .. } => return false,
        };
        *self = Self::Closing { used, end };
        true
    }

    /// Takes the runner as gone. The lease ends with `end` unless it was closing, whose end stays,
    /// and a ready lease's time counts until `at`.
    pub(super) fn report(&mut self, at: Duration, end: End) {
        self.close(at, end);
        *self = match mem::replace(self, Self::Starting) {
            Self::Closing { used, end } => Self::Ended { used, end },
            other @ (Self::Starting | Self::Ready { .. } | Self::Ended { .. }) => other,
        };
    }

    fn used(&self, now: Duration) -> Duration {
        match *self {
            Self::Starting => Duration::ZERO,
            Self::Ready { since } => now.saturating_sub(since),
            Self::Closing { used, .. } | Self::Ended { used, .. } => used,
        }
    }
}

impl Work {
    pub(super) fn name(&self) -> String {
        match self {
            Self::Command { number, .. } => format!("command {number}"),
            Self::Transfer { number, .. } => format!("transfer {number}"),
        }
    }

    fn ended(&self) -> bool {
        match self {
            Self::Command { ended, .. } => ended.is_some(),
            Self::Transfer { ended, .. } => ended.is_some(),
        }
    }
}

impl Lease {
    pub(super) fn running(&self) -> Option<&Work> {
        self.last.as_ref().filter(|work| !work.ended())
    }

    /// Takes in the work that `work` builds from the lease's next number, and returns the number.
    pub(super) fn accept(&mut self, work: impl FnOnce(u64) -> Work, now: Duration) -> u64 {
        assert!(
            matches!(self.state, State::Ready { since } if since <= now),
            "a lease took work before its runner was ready, though the core gives work only to a \
             ready lease, and its clock doesn't go back"
        );
        assert!(
            self.running().is_none() && self.working.is_none(),
            "a lease took work while it ran some, though the core gives a lease one command or \
             transfer at a time"
        );
        let number = self.commands;
        self.commands += 1;
        self.last = Some(work(number));
        self.working = Some(now);
        number
    }

    // A report of any work but the last changes nothing.
    pub(super) fn command_ended(
        &mut self,
        number: u64,
        ended: (CommandEnd, String, String),
        at: Duration,
    ) {
        if let Some(Work::Command {
            number: last,
            ended: end,
        }) = &mut self.last
            && *last == number
        {
            *end = Some(ended);
            self.rest(at);
        }
    }

    pub(super) fn transfer_ended(&mut self, number: u64, ended: TransferEnd, at: Duration) {
        if let Some(Work::Transfer {
            number: last,
            ended: end,
        }) = &mut self.last
            && *last == number
        {
            *end = Some(ended);
            self.rest(at);
        }
    }

    pub(super) fn close(&mut self, at: Duration, end: End) -> bool {
        self.rest(at);
        self.state.close(at, end)
    }

    pub(super) fn report(&mut self, at: Duration, end: End) {
        self.rest(at);
        self.state.report(at, end);
    }

    /// The time the lease was busy, from when work was accepted until its end was reported or the
    /// lease was closed, and the time it was ready and not busy, up to `now`.
    pub(super) fn busy_idle(&self, now: Duration) -> (Duration, Duration) {
        let working = (self.working).map_or(Duration::ZERO, |since| now.saturating_sub(since));
        let busy = self.busy + working;
        (busy, self.state.used(now).saturating_sub(busy))
    }

    fn rest(&mut self, at: Duration) {
        if let Some(since) = self.working.take() {
            self.busy += at.saturating_sub(since);
        }
    }
}

impl Leases {
    /// Opens a lease in the first free instance of this holder and grant.
    pub(super) fn open(
        &mut self,
        (holder, grant): (Caller, SessionId),
        life: Duration,
        now: Duration,
    ) -> LeaseId {
        let taken: BTreeSet<_> = self
            .active()
            .filter(|lease| lease.grant == grant && lease.holder == holder)
            .map(|lease| lease.instance)
            .collect();
        let mut instance = 0;
        while taken.contains(&instance) {
            instance += 1;
        }
        let lease = LeaseId(self.0.len() as u64);
        self.0.push(Lease {
            holder,
            grant,
            opened: now,
            life,
            instance,
            state: State::Starting,
            commands: 0,
            last: None,
            busy: Duration::ZERO,
            working: None,
        });
        lease
    }

    pub(super) fn find(&self, number: u64) -> Option<LeaseId> {
        let index = usize::try_from(number).ok()?;
        (index < self.0.len()).then_some(LeaseId(number))
    }

    /// Closes each lease that `which` selects and that is not closing or ended, and returns them.
    pub(super) fn close_where(
        &mut self,
        now: Duration,
        which: impl Fn(&Lease) -> bool,
    ) -> Vec<LeaseId> {
        let mut closed = Vec::new();
        for (index, lease) in self.0.iter_mut().enumerate() {
            if which(lease) && lease.close(now, End::Closed) {
                closed.push(LeaseId(index as u64));
            }
        }
        closed
    }

    pub(super) fn all_ended(&self) -> bool {
        self.active().next().is_none()
    }

    pub(super) fn active(&self) -> impl Iterator<Item = &Lease> {
        self.0
            .iter()
            .filter(|lease| !matches!(lease.state, State::Ended { .. }))
    }

    pub(super) fn holds(&self, holder: Caller) -> bool {
        self.active().any(|lease| lease.holder == holder)
    }

    pub(super) fn usage(&self, grant: SessionId, holder: Caller, now: Duration) -> Usage {
        let mut usage = Usage::default();
        for (key, lease) in self.keyed() {
            if key == (holder, grant) {
                usage.add(lease, now);
            }
        }
        usage
    }

    /// Each lease, with the holder and grant whose usage it counts toward. Closing and ended
    /// leases count too, since the time and commands they spent stay spent.
    fn keyed(&self) -> impl Iterator<Item = ((Caller, SessionId), &Lease)> {
        self.0
            .iter()
            .map(|lease| ((lease.holder, lease.grant), lease))
    }
}

impl Index<LeaseId> for Leases {
    type Output = Lease;

    fn index(&self, lease: LeaseId) -> &Lease {
        &self.0[usize::try_from(lease.0).unwrap_or(usize::MAX)]
    }
}

impl IndexMut<LeaseId> for Leases {
    fn index_mut(&mut self, lease: LeaseId) -> &mut Lease {
        &mut self.0[usize::try_from(lease.0).unwrap_or(usize::MAX)]
    }
}

impl Lease {
    /// When the lease ends, ready since `since`: its life from then, or sooner if its grant's
    /// cumulative time runs out. `budget` is that time, if the grant has one, and what the
    /// lease's holder has used of the grant by `now`, which counts this lease among the ready ones.
    /// What is left of that time is shared equally among the holder's ready leases of the grant,
    /// so the end moves as leases come and go.
    pub(super) fn ready_end(
        &self,
        since: Duration,
        now: Duration,
        budget: Option<(Duration, Usage)>,
    ) -> Duration {
        let own = since.saturating_add(self.life);
        let Some((total, usage)) = budget else {
            return own;
        };
        assert!(
            usage.ready > 0,
            "a ready lease's end was asked with a usage that counts no ready lease, though each \
             caller counts the leases of this one's holder and grant, this one among them"
        );
        let left = total.saturating_sub(usage.used);
        let share = left / usage.ready;
        // Each ready lease spends the time left at once, so it lasts a share of it, rounded up, so
        // that once the share has passed for each, the time has run out.
        let share = if share * usage.ready < left {
            share + Duration::from_nanos(1)
        } else {
            share
        };
        own.min(now.saturating_add(share))
    }
}

impl Core<'_> {
    fn lease_ends(&self) -> impl Iterator<Item = (LeaseId, Duration)> + '_ {
        let ready = self
            .leases
            .0
            .iter()
            .enumerate()
            .filter_map(|(index, lease)| {
                let State::Ready { since } = lease.state else {
                    return None;
                };
                Some((LeaseId(index as u64), lease, since))
            });
        let mut budgets = BTreeMap::new();
        for (_, lease, _) in ready.clone() {
            if let Some(total) = self.workflow.session(lease.grant).cumulative() {
                budgets
                    .entry((lease.holder, lease.grant))
                    .or_insert((total, Usage::default()));
            }
        }
        if !budgets.is_empty() {
            for (key, lease) in self.leases.keyed() {
                if let Some((_, usage)) = budgets.get_mut(&key) {
                    usage.add(lease, self.now);
                }
            }
        }
        ready.map(move |(id, lease, since)| {
            let budget = budgets.get(&(lease.holder, lease.grant)).copied();
            (id, lease.ready_end(since, self.now, budget))
        })
    }

    pub(super) fn leases_due(&self) -> Option<Duration> {
        self.lease_ends().map(|(_, end)| end).min()
    }

    pub(super) fn expire_leases(&mut self, actions: &mut Vec<Action>) {
        // Every end is read before any lease closes: a close changes the others' shares, and leases
        // that fall due together must expire together.
        let due: Vec<_> = self
            .lease_ends()
            .filter_map(|(id, end)| (self.now >= end).then_some(id))
            .collect();
        for id in due {
            if self.leases[id].close(self.now, End::Expired) {
                actions.push(Action::CloseLease { lease: id });
            }
        }
    }

    pub(super) fn on_lease(&mut self, lease: LeaseId, apply: impl FnOnce(&mut Lease)) {
        if let Some(lease) = self.leases.find(lease.0) {
            apply(&mut self.leases[lease]);
        }
    }
}
