use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{Io as _, ModelOperation as Op, Observation, Ready, SimulationFault as Fault, World};
use crate::model::{Completion, Request, Storage, Task};
use crate::sandbox::PUMPKIN;

pub(super) struct Pending {
    due: Duration,
    state: State,
}

enum State {
    Writing(Request),
    Delivering(Result<Completion, String>),
}

fn operation(request: &Request) -> Op {
    match request.task {
        Task::Start(_) => Op::Request,
        Task::Data(_) => Op::Response,
        Task::Finish => Op::Sync,
    }
}

impl World<'_> {
    pub(super) fn record_model(&mut self, request: Request) -> Result<Option<Completion>, String> {
        assert!(self.capture.is_none());
        let op = operation(&request);
        if let Some(fault @ Fault::DelayModel(target, delay)) = self.storage.fault.get()
            && target == op
            && self.storage.inject(fault)
        {
            self.capture = Some(Pending {
                due: self.delayed(delay)?,
                state: State::Writing(request),
            });
            return Ok(None);
        }
        let fault = self.storage.fault.get();
        self.models.storage.failure = match fault {
            Some(Fault::FailModelItem) if op == Op::Request => Some(Failure::Link),
            Some(Fault::FailModel(target)) if op == target => Some(match op {
                Op::Request => Failure::Create,
                Op::Response => Failure::Append,
                Op::Sync => Failure::Sync,
            }),
            _ => None,
        };
        let armed = self.models.storage.failure.is_some();
        let done = self.write_model(request);
        if armed
            && self.models.storage.failure.take().is_none()
            && let Some(fault) = fault
        {
            assert!(self.storage.inject(fault));
        }
        if self.storage.inject(Fault::LoseModelReply(op)) {
            self.capture = Some(Pending {
                due: self.now(),
                state: State::Delivering(Err("model storage stopped before replying".into())),
            });
            return Ok(None);
        }
        if let Some(fault @ Fault::DelayModelReply(target, delay)) = fault
            && target == op
            && self.storage.inject(fault)
        {
            self.capture = Some(Pending {
                due: self.delayed(delay)?,
                state: State::Delivering(Ok(done)),
            });
            return Ok(None);
        }
        Ok(Some(done))
    }

    fn write_model(&mut self, request: Request) -> Completion {
        self.storage.observe(Observation::ModelRecord {
            number: request.number,
            operation: operation(&request),
        });
        self.models.execute(request)
    }

    pub(super) fn model_ready(&mut self, timeout: &mut Duration, ready: &mut Vec<Ready>) {
        if let Some(request) = &self.capture {
            let left = request.due.saturating_sub(self.now());
            if left.is_zero() {
                ready.push(Ready::Captured(self.take_model()));
            } else {
                *timeout = (*timeout).min(left);
            }
        }
    }

    pub(super) fn finish_model(&mut self) -> Result<Option<Completion>, String> {
        let pending = self
            .capture
            .as_ref()
            .ok_or("the model storage reply was lost")?;
        self.delay = pending.due.saturating_sub(self.now());
        self.delay.is_zero().then(|| self.take_model()).transpose()
    }

    fn take_model(&mut self) -> Result<Completion, String> {
        let pending = self
            .capture
            .take()
            .ok_or("the model storage reply was lost")?;
        assert!(pending.due <= self.now());
        match pending.state {
            State::Writing(request) => Ok(self.write_model(request)),
            State::Delivering(done) => done,
        }
    }
}

#[derive(Default)]
pub(super) struct Memory {
    pub(super) files: BTreeMap<PathBuf, Vec<u8>>,
    bytes: u64,
    failure: Option<Failure>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    Create,
    Link,
    Append,
    Sync,
}

impl Memory {
    fn check(&mut self, op: Failure) -> io::Result<()> {
        if self.failure == Some(op) {
            self.failure = None;
            return Err(io::Error::other("the model storage operation failed"));
        }
        Ok(())
    }
}

impl Storage for Memory {
    type File = PathBuf;

    fn create(&mut self, name: &Path) -> io::Result<PathBuf> {
        if name.parent() == Some(Path::new("")) {
            self.check(Failure::Create)?;
        }
        let path = Path::new("model").join(name);
        if self.files.contains_key(&path) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if self.files.len() as u64 >= PUMPKIN.entries {
            return Err(io::Error::other(
                "the simulated model record has too many files",
            ));
        }
        self.files.insert(path.clone(), Vec::new());
        Ok(path)
    }

    fn append(&mut self, path: &mut PathBuf, bytes: &[u8]) -> io::Result<()> {
        self.check(Failure::Append)?;
        // Give the simulated model record as much space as a collected tree.
        let total = self.bytes.saturating_add(bytes.len() as u64);
        if total > PUMPKIN.bytes {
            return Err(io::Error::other("the simulated model record is full"));
        }
        let file = self.files.get_mut(path).ok_or(io::ErrorKind::NotFound)?;
        file.extend_from_slice(bytes);
        self.bytes = total;
        Ok(())
    }

    fn prepare_items(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn exists(&self, name: &Path) -> io::Result<bool> {
        Ok(self.files.contains_key(&Path::new("model").join(name)))
    }

    fn link(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.check(Failure::Link)?;
        let to = Path::new("model").join(to);
        if self.files.contains_key(&to) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        // Only the new link is read. The temporary name is unlinked next.
        let source = self
            .files
            .get_mut(&Path::new("model").join(from))
            .ok_or(io::ErrorKind::NotFound)?;
        let bytes = std::mem::take(source);
        self.files.insert(to, bytes);
        Ok(())
    }

    fn remove(&mut self, name: &Path) -> io::Result<()> {
        let bytes = self
            .files
            .remove(&Path::new("model").join(name))
            .ok_or(io::ErrorKind::NotFound)?;
        self.bytes -= bytes.len() as u64;
        Ok(())
    }

    fn sync(&mut self, _: &PathBuf) -> io::Result<()> {
        self.check(Failure::Sync)
    }
}
