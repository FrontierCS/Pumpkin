//! A driver's build queue. A contended build keeps its inputs and its place in
//! the language plan until the lock can be acquired or the driver is cancelled.

use std::num::NonZeroUsize;

use lang::{Declared, Problems, ReadyBuild, Resolution, Resolver, TargetedPlan};
use placement::Placed;
use schema::ir::Image;
use stdx::WaitError;

pub trait Service: Sized {
    type Target;
    type Prepared;
    type Built: AsRef<Image>;
    type Waiting;

    fn prepare(&mut self, declared: Declared<'_, Self::Prepared>)
    -> Result<Self::Prepared, String>;
    fn probe(
        &mut self,
        prepared: &Self::Prepared,
        target: &Self::Target,
    ) -> Result<Option<Self::Built>, String>;
    fn start(&mut self, request: Request<'_, Self>) -> Result<Start<Self>, WaitError>;
    fn finish(&mut self) -> Option<(usize, Result<Self::Built, String>)>;
    fn interrupted(&mut self) -> Option<String>;
    fn cancel(&mut self) -> Vec<usize>;
}

pub enum Request<'a, S: Service> {
    Ready(ReadyBuild<'a, S::Prepared, S::Built, S::Target>),
    Retry(usize, S::Waiting),
}

impl<S: Service> Request<'_, S> {
    pub fn index(&self) -> usize {
        match self {
            Self::Ready(build) => build.index,
            Self::Retry(index, _) => *index,
        }
    }
}

pub enum Start<S: Service> {
    Cached(S::Built),
    Waiting(S::Waiting),
    Running,
}

pub struct Driver<S: Service> {
    pub service: S,
    waiting: Vec<(usize, S::Waiting)>,
    resolution: Resolution<S::Target, S::Prepared, S::Built>,
    placed: Option<Placed>,
}

impl<S: Service> Driver<S> {
    pub fn schedule(
        placed: Placed,
        plan: TargetedPlan<S::Target>,
        jobs: NonZeroUsize,
        mut service: S,
    ) -> Result<Self, Problems> {
        let mut waiting = Vec::new();
        let resolution = plan.schedule(
            jobs,
            &mut Queue {
                service: &mut service,
                waiting: &mut waiting,
            },
        )?;
        Ok(Self {
            service,
            waiting,
            resolution,
            placed: Some(placed),
        })
    }

    /// Only the image digests may change as builds finish. Retain the initial assignments.
    pub fn step(&mut self) -> Result<Option<Result<Placed, Problems>>, String> {
        let mut queue = Queue {
            service: &mut self.service,
            waiting: &mut self.waiting,
        };
        let Some(resolved) = self.resolution.step(&mut queue) else {
            return Ok(None);
        };
        let placed = self.placed.take().ok_or("the build has already finished")?;
        Ok(Some(match resolved {
            Ok(workflow) => Ok(placed.with_built_workflow(workflow)?),
            Err(problems) => Err(problems),
        }))
    }
}

struct Queue<'a, S: Service> {
    service: &'a mut S,
    waiting: &'a mut Vec<(usize, S::Waiting)>,
}

impl<S: Service> Resolver<S::Target> for Queue<'_, S> {
    type Prepared = S::Prepared;
    type Built = S::Built;

    fn prepare(
        &mut self,
        _: usize,
        declared: Declared<'_, S::Prepared>,
        _: &S::Target,
    ) -> Result<S::Prepared, String> {
        self.service.prepare(declared)
    }

    fn probe(
        &mut self,
        _: usize,
        prepared: &S::Prepared,
        target: &S::Target,
    ) -> Result<Option<S::Built>, String> {
        self.service.probe(prepared, target)
    }

    fn step(
        &mut self,
        ready: Vec<ReadyBuild<'_, S::Prepared, S::Built, S::Target>>,
    ) -> Vec<(usize, Result<S::Built, String>)> {
        let mut ended = Vec::new();
        let waiting = std::mem::take(self.waiting);
        let mut batch = ready.into_iter().map(Request::Ready).chain(
            waiting
                .into_iter()
                .map(|(index, pending)| Request::Retry(index, pending)),
        );
        let mut stopped = Vec::new();
        while let Some(request) = batch.next() {
            let index = request.index();
            match self.service.start(request) {
                Ok(Start::Cached(built)) => ended.push((index, Ok(built))),
                Ok(Start::Running) => {}
                Ok(Start::Waiting(pending)) => self.waiting.push((index, pending)),
                Err(WaitError::Failed(why)) => ended.push((index, Err(why))),
                Err(WaitError::Interrupted) => {
                    stopped.push(index);
                    stopped.extend(batch.map(|item| item.index()));
                    break;
                }
            }
        }
        let signal = self.service.interrupted();
        if signal.is_some() || !stopped.is_empty() {
            let why = signal.unwrap_or_else(|| "interrupted".to_owned());
            stopped.extend(self.service.cancel());
            stopped.extend(self.waiting.drain(..).map(|(i, _)| i));
            for index in stopped {
                ended.push((index, Err(why.clone())));
            }
        } else if ended.is_empty() {
            ended.extend(self.service.finish());
        }
        ended
    }
}
