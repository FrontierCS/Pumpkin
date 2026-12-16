use std::time::Duration;

use super::super::trees::{Completion, Key, Part, Request, Task};
use super::{Entry, Io as _, Observation, Ready, SimulationFault as Fault, TreeOperation, World};

pub(super) struct Pending {
    pub due: Duration,
    state: State,
}

enum State {
    Performing(Request),
    Delivering(Completion),
}

fn operation(request: &Request) -> Option<TreeOperation> {
    Some(match &request.task {
        Task::Prepare(_) => TreeOperation::LeaseLog,
        Task::Open(..) => TreeOperation::Open,
        Task::Write(parts) if parts.iter().any(|part| matches!(part, Part::Data(_))) => {
            match request.key {
                Key::Transfer { .. } => TreeOperation::Stage,
                _ => TreeOperation::Write,
            }
        }
        Task::Finish(Some(_)) => TreeOperation::Readback,
        Task::Next(_) => TreeOperation::ReadStaged,
        Task::Write(_) | Task::Finish(None) | Task::Retire => return None,
    })
}

impl World<'_> {
    pub(super) fn submit_tree(&mut self, request: Request) -> Result<Option<Completion>, String> {
        assert!(self.tree_request.is_none());
        let Some(op) = operation(&request) else {
            return Ok(Some(self.trees.execute(request)));
        };
        if let Some(fault @ Fault::DelayTree(target, delay)) = self.storage.fault.get()
            && target == op
            && self.storage.inject(fault)
        {
            self.tree_request = Some(Pending {
                due: self.delayed(delay)?,
                state: State::Performing(request),
            });
            return Ok(None);
        }
        let fail = self.storage.fault.get() == Some(Fault::FailTree(op));
        if fail {
            self.trees.files().fail_next();
        }
        let done = self.trees.execute(request);
        // A directory entry in a staged tree needs no file read.
        if fail && self.trees.files().failed() {
            assert!(self.storage.inject(Fault::FailTree(op)));
        }
        self.storage.observe(Observation::Tree(op));
        if self.storage.inject(Fault::LoseTreeReply(op)) {
            return Err("tree storage stopped before replying".into());
        }
        if let Some(fault @ Fault::DelayTreeReply(target, delay)) = self.storage.fault.get()
            && target == op
            && self.storage.inject(fault)
        {
            self.tree_request = Some(Pending {
                due: self.delayed(delay)?,
                state: State::Delivering(done),
            });
            return Ok(None);
        }
        Ok(Some(done))
    }

    pub(super) fn tree_ready(&mut self, timeout: &mut Duration, ready: &mut Vec<Ready>) {
        if let Some(pending) = &self.tree_request {
            let left = pending.due.saturating_sub(self.now());
            if !left.is_zero() {
                *timeout = (*timeout).min(left);
            } else if let Some(done) = self.take_tree() {
                ready.push(Ready::Tree(done));
            }
        }
    }

    fn take_tree(&mut self) -> Option<Completion> {
        let pending = self.tree_request.take()?;
        assert!(pending.due <= self.now());
        Some(match pending.state {
            State::Performing(request) => {
                if let Some(op) = operation(&request) {
                    self.storage.observe(Observation::Tree(op));
                }
                self.trees.execute(request)
            }
            State::Delivering(done) => done,
        })
    }

    pub(super) fn finish_trees(&mut self) {
        self.take_tree();
        self.logged
            .extend(self.trees.close().into_iter().map(Entry::Note));
    }
}
