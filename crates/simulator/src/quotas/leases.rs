use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::Duration;

use decision::{Action, Event, LeaseId};
use runtime::Simulation;
use schema::ir::{Argv, Container, Name};
use schema::sandbox::op::{
    CallReply, CommandStatus, Last, LeaseRemaining, LeaseReply, LeaseState, OpCall, OpReply,
    OutputReply, Receipt, SessionOp, TransferEnd, TransferStatus,
};

use super::{Batch, Case, NOW, Replies, STEP};

fn call(name: &'static str) -> OpCall {
    OpCall::Call {
        grant: Name::from_static(name),
        arguments: BTreeMap::new(),
    }
}

fn session(name: &'static str, op: SessionOp) -> OpCall {
    OpCall::Session {
        grant: Name::from_static(name),
        op,
    }
}

fn open(seconds: Option<NonZeroU64>) -> OpCall {
    session(
        "box",
        SessionOp::Open {
            instance_seconds: seconds,
        },
    )
}

fn status(lease: u64) -> OpCall {
    session("box", SessionOp::Status { lease })
}

fn close(lease: u64) -> OpCall {
    session("box", SessionOp::Close { lease })
}

fn run(lease: u64, timeout_seconds: Option<NonZeroU64>) -> OpCall {
    let argv = Argv::try_from(vec!["sleep".to_owned(), "3600".to_owned()]).unwrap();
    session(
        "box",
        SessionOp::Run {
            lease,
            container: Container::Main,
            argv,
            timeout_seconds,
        },
    )
}

fn sleeping() -> Last {
    Last::Command(CommandStatus {
        command: 0,
        end: None,
        stdout: String::new(),
        stderr: String::new(),
    })
}

fn left(instances: u32, instance_seconds: u64, cumulative: u64, commands: u64) -> LeaseRemaining {
    LeaseRemaining {
        instances,
        instance_seconds,
        cumulative_seconds: Some(cumulative),
        commands: Some(commands),
    }
}

impl<'a> Replies<'a> {
    fn lease(&mut self, lease: u64, remaining: LeaseRemaining) {
        assert_eq!(
            self.next(),
            &OpReply::Lease(LeaseReply { lease, remaining })
        );
    }

    fn status(
        &mut self,
        lease: u64,
        state: LeaseState,
        remaining: LeaseRemaining,
        elapsed: u64,
        busy: u64,
        idle: u64,
    ) -> Option<&'a Last> {
        let reply = self.next();
        let OpReply::LeaseStatus(status) = reply else {
            unreachable!("missing status for lease {lease}: {reply:?}")
        };
        assert_eq!(status.lease, lease);
        assert_eq!(status.state, state);
        assert_eq!(status.remaining, remaining);
        assert_eq!(status.elapsed_seconds, elapsed);
        assert_eq!(status.busy_seconds, busy);
        assert_eq!(status.idle_seconds, idle);
        assert_eq!(status.failure, None);
        status.last.as_ref()
    }
}

impl Case {
    pub(super) fn split(&self, batch: &mut Batch) {
        let width = self.instances;
        let n = self.seconds;
        let budget = self.budget();
        let mut owner = vec![(NOW, open(None))];
        owner.extend((1..=width).map(|_| (STEP, open(None))));
        owner.extend([
            (NOW, run(0, NonZeroU64::new(n + 1))),
            (NOW, run(0, None)),
            (NOW, run(0, None)),
            (NOW, run(1, None)),
            (NOW, status(0)),
            (Duration::from_secs(n + 1), status(0)),
        ]);
        owner.extend((1..width).map(|id| (NOW, status(u64::from(id)))));
        owner.extend([(NOW, run(0, None)), (NOW, open(None))]);
        let own = u64::from(width);
        let peer = vec![
            (STEP * (width + 1), status(u64::MAX)),
            (NOW, status(0)),
            (NOW, run(0, None)),
            (NOW, close(0)),
            (NOW, open(None)),
            (STEP, run(own, None)),
            (STEP, status(own)),
            (NOW, close(own)),
            (STEP, status(own)),
        ];
        let report = self.ops(batch, owner, peer);
        let mut replies = Replies(report.replies.iter());
        for id in 0..width {
            let time = budget - u64::from(id > 0);
            replies.lease(u64::from(id), left(width - 1 - id, 3 * n, time, 1));
        }
        replies.refused(&format!("has {width} leases open"));
        replies.refused(&format!("lease 0 has left, {n} s"));
        let busy = left(0, 3 * n - 1, budget - 1, 0);
        replies.lease(0, busy);
        replies.refused("lease 0 runs command 0");
        replies.refused("no commands left");
        assert_eq!(
            replies.status(0, LeaseState::Running, busy, 0, 0, 0),
            Some(&sleeping())
        );
        replies.hidden("lease", &[0, 0, 0]);
        replies.lease(own, left(width - 1, 3 * n, budget, 1));
        let running = left(width - 1, 3 * n - 1, budget - 1, 0);
        replies.lease(own, running);
        let last = replies.status(own, LeaseState::Running, running, 0, 0, 0);
        assert_eq!(last, Some(&sleeping()));
        replies.lease(own, left(width - 1, 0, budget - 1, 0));
        let closed = left(width, 0, budget - 1, 0);
        assert_eq!(
            replies.status(own, LeaseState::Closed, closed, 0, 0, 0),
            last
        );
        let expired = left(width, 0, 0, 0);
        assert_eq!(
            replies.status(0, LeaseState::Expired, expired, n + 1, n, 0),
            Some(&sleeping())
        );
        for id in 1..width {
            let last = replies.status(u64::from(id), LeaseState::Expired, expired, n + 1, 0, n);
            assert_eq!(last, None);
        }
        replies.refused("lease 0 has ended");
        replies.refused("no time left");
        assert_eq!(replies.0.next(), None);

        self.tied_expiry(&report);
        batch.quotas.leases_expired_together += u64::from(width);
    }

    fn tied_expiry(&self, report: &Simulation) {
        let width = self.instances;
        let mut ready = Vec::new();
        for (at, event, actions) in &report.events {
            if let Event::LeaseReady { lease } = event
                && lease.0 < u64::from(width)
            {
                assert_eq!(lease.0, ready.len() as u64);
                ready.push(*at);
            }
            if event == &Event::Tick {
                let tied = (0..width).map(|id| Action::CloseLease {
                    lease: LeaseId(u64::from(id)),
                });
                assert!(actions.iter().cloned().eq(tied));
                assert_eq!(ready.len(), width as usize);
                // The sum first reaches the budget on the last nanosecond.
                let used: Duration = ready
                    .iter()
                    .map(|since| at.checked_sub(*since).unwrap())
                    .sum();
                let total = Duration::from_secs(self.budget());
                assert!(used >= total && used < total + Duration::from_nanos(u64::from(width)));
                return;
            }
        }
        unreachable!("the leases must expire together before the owner asks again");
    }

    pub(super) fn reopen(&self, batch: &mut Batch) {
        let life = 3 * self.seconds;
        let budget = self.budget();
        let missing = SessionOp::Run {
            lease: 0,
            container: "absent".to_owned().try_into().unwrap(),
            argv: Argv::try_from(vec!["cat".to_owned()]).unwrap(),
            timeout_seconds: None,
        };
        let too_long = SessionOp::Run {
            lease: 0,
            container: Container::Main,
            argv: Argv::try_from(vec!["echo".to_owned(), "it's".to_owned()]).unwrap(),
            timeout_seconds: NonZeroU64::new(1),
        };
        let second = Duration::from_secs(1);
        let owner = vec![
            (NOW, open(NonZeroU64::new(life + 1))),
            (NOW, open(NonZeroU64::new(1))),
            (STEP, run(0, None)),
            (NOW, status(0)),
            (NOW, session("other", SessionOp::Status { lease: 0 })),
            (NOW, call("box")),
            (NOW, session("check", SessionOp::Status { lease: 0 })),
            (NOW, session("finish", SessionOp::Status { lease: 0 })),
            (NOW, session("missing", SessionOp::Status { lease: 0 })),
            (second, status(0)),
            (NOW, session("box", missing)),
            (NOW, session("box", too_long)),
            (NOW, run(0, None)),
            (second, status(0)),
            (NOW, open(None)),
            (STEP, status(1)),
            (NOW, run(1, None)),
            (NOW, close(1)),
            (STEP, status(1)),
        ];
        let report = self.ops(batch, owner, vec![]);
        let mut replies = Replies(report.replies.iter());
        replies.refused(&format!("longer than `box` lets a lease last, {life} s"));
        let full = left(0, 1, budget, 1);
        replies.lease(0, full);
        replies.refused("lease 0 is still starting");
        assert_eq!(replies.status(0, LeaseState::Starting, full, 0, 0, 0), None);
        replies.refused("lease 0 is `box`'s");
        replies.refused("`box` is a session");
        replies.refused("`check` is a job function");
        replies.refused("`finish` is an output grant");
        replies.refused("no grant named `missing`");
        let ready = left(0, 0, budget - 1, 1);
        assert_eq!(replies.status(0, LeaseState::Ready, ready, 1, 0, 0), None);
        replies.refused("no container `absent`");
        replies.refused(
            r"lease 0 has left, 0 s: run it again as `sandboxctl call box.run 0 -- echo 'it'\''s'`",
        );
        replies.lease(0, left(0, 0, budget - 1, 0));
        let expired = left(1, 0, budget - 1, 0);
        assert_eq!(
            replies.status(0, LeaseState::Expired, expired, 2, 0, 0),
            Some(&sleeping())
        );
        replies.lease(1, left(0, life, budget - 1, 0));
        let active = left(0, life - 1, budget - 2, 0);
        assert_eq!(replies.status(1, LeaseState::Ready, active, 0, 0, 0), None);
        replies.refused("no commands left");
        replies.lease(1, left(0, 0, budget - 2, 0));
        let closed = left(1, 0, budget - 2, 0);
        assert_eq!(replies.status(1, LeaseState::Closed, closed, 0, 0, 0), None);
        assert_eq!(replies.0.next(), None);
    }

    pub(super) fn close_during_transfer(&self, batch: &mut Batch) {
        let put = session(
            "box",
            SessionOp::Put {
                lease: 0,
                container: Container::Main,
                tree: "/workspace/source".to_owned().try_into().unwrap(),
                to: "/work/input".to_owned().try_into().unwrap(),
                replace: false,
            },
        );
        let owner = vec![
            (NOW, open(None)),
            (STEP, put.clone()),
            (STEP, status(0)),
            (NOW, run(0, None)),
            (NOW, put),
            (NOW, close(0)),
            (NOW, status(0)),
            (NOW, open(None)),
            (Duration::from_secs(1), status(0)),
            (NOW, call("finish")),
            (NOW, status(0)),
        ];
        let report = self.ops(batch, owner, vec![]);
        let mut replies = Replies(report.replies.iter());
        let n = self.seconds;
        replies.lease(0, left(0, 3 * n, n, 1));
        let running = left(0, 3 * n - 1, n - 1, 0);
        replies.lease(0, running);
        let transfer = Last::Transfer(TransferStatus {
            transfer: 0,
            end: None,
        });
        assert_eq!(
            replies.status(0, LeaseState::Running, running, 0, 0, 0),
            Some(&transfer)
        );
        replies.refused("runs transfer 0, one at a time: run a command");
        replies.refused("runs transfer 0, one at a time: put a tree");
        let closing = left(0, 0, n - 1, 0);
        replies.lease(0, closing);
        let failed = replies.status(0, LeaseState::Closing, closing, 0, 0, 0);
        let Some(Last::Transfer(TransferStatus {
            transfer: 0,
            end: Some(TransferEnd::Failed(why)),
        })) = failed
        else {
            unreachable!("closing the lease must interrupt the active transfer")
        };
        assert!(why.contains("end cut the transfer short"));
        replies.refused("1 of them `closing`");
        let closed = left(1, 0, n - 1, 0);
        assert_eq!(
            replies.status(0, LeaseState::Closed, closed, 1, 0, 0),
            failed
        );
        let output = OutputReply {
            returned: Receipt::Accepted,
            remaining_seconds: 5,
        };
        assert_eq!(replies.next(), &OpReply::Call(CallReply::Output(output)));
        replies.refused("your work has ended");
        self.failed_transfer(&report, "end cut the transfer short");
        assert_eq!(replies.0.next(), None);
    }
}
