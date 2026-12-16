//! A model request can wait on either socket. A response frame must leave the
//! sandbox queue before we read another one or start the next idle timer.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::num::NonZeroU64;
use std::time::Duration;

use decision::{Caller, Core, JobId};
use gateway::ModelRequest;
use route::stream::{Action, Rejected, Transfer};
use route::{Admission, Answer, Bar, Cut, Route, Serving, Upstream};
use schema::ir::{Api, Name};
use schema::workflow::{AgentId, ByRole, RoleId, Workflow};
use stdx::Context as _;
use stdx::reactor::Interest;

use super::{Endpoint, Io, Owner, Session, Stage, Which};
use crate::budget::Budget;
use crate::log::{Entry, ModelAnswer};
use crate::model::{self, Capture, Failures};

mod capture;
use capture::{Finished, Recordings};

pub(super) struct Table {
    entries: Vec<(Route, Upstream)>,
    names: Vec<(Name, Api)>,
}

pub(super) fn tables(
    workflow: &Workflow,
    routes: &ByRole<Vec<Serving>>,
) -> BTreeMap<RoleId, Table> {
    workflow
        .roles()
        .filter_map(|(role, _)| {
            let servings = routes.get(role);
            (!servings.is_empty()).then(|| {
                (
                    role,
                    Table {
                        entries: model::entries(servings),
                        names: servings.iter().map(|s| (s.name.clone(), s.api)).collect(),
                    },
                )
            })
        })
        .collect()
}

pub(super) struct Routing<'w> {
    tables: &'w BTreeMap<RoleId, Table>,
    budgets: BTreeMap<RoleId, Budget<'w>>,
    over: BTreeMap<JobId, u64>,
    pub(super) failures: Failures,
    pub(super) ended: Vec<(u64, u32)>,
    next: u64,
    active: BTreeMap<u64, Exchange<'w>>,
    recordings: Recordings,
}

struct Client {
    slot: u64,
    request: u32,
    number: u64,
    role: RoleId,
    caller: Caller,
    owner: Option<AgentId>,
    capture: Capture,
}

struct Exchange<'w> {
    client: Client,
    transfer: Transfer<'w>,
    wait: Wait,
}

#[derive(PartialEq, Eq)]
enum Wait {
    Upstream,
    Downstream,
    RecordingAndDownstream,
    Recording,
    Ready,
    Failed(Cut),
}

impl Wait {
    fn failed(kind: ErrorKind) -> Self {
        Self::Failed(if kind == ErrorKind::TimedOut {
            Cut::Deadline
        } else {
            Cut::Upstream
        })
    }
}

impl<'w> Routing<'w> {
    pub(super) fn new(
        workflow: &Workflow,
        tables: &'w BTreeMap<RoleId, Table>,
        budgets: BTreeMap<RoleId, Budget<'w>>,
    ) -> Self {
        Self {
            tables,
            budgets,
            over: BTreeMap::new(),
            failures: Failures::default(),
            ended: Vec::new(),
            next: 0,
            active: BTreeMap::new(),
            recordings: Recordings::new(workflow),
        }
    }

    pub(super) fn over_budget(&self, job: JobId) -> Option<NonZeroU64> {
        self.over.get(&job).copied().and_then(NonZeroU64::new)
    }

    pub(super) fn due(&self) -> Duration {
        self.active
            .values()
            .map(|exchange| match exchange.wait {
                Wait::Ready | Wait::Failed(_) => Duration::ZERO,
                _ => exchange.transfer.deadline(),
            })
            .min()
            .unwrap_or(Duration::MAX)
    }

    pub(super) fn ready(&mut self, number: u64, failure: Option<ErrorKind>) {
        if let Some(exchange) = self.active.get_mut(&number) {
            if let Some(kind) = failure {
                exchange.wait = Wait::failed(kind);
            } else if exchange.wait == Wait::Upstream {
                exchange.wait = Wait::Ready;
            }
        }
    }

    pub(super) fn resume(&mut self, number: u64) {
        // The last write can complete after the run has cancelled the request.
        if let Some(exchange) = self.active.get_mut(&number) {
            match exchange.wait {
                Wait::Downstream => exchange.wait = Wait::Ready,
                Wait::RecordingAndDownstream => exchange.wait = Wait::Recording,
                _ => {}
            }
        }
    }

    fn start(
        &mut self,
        client: &mut Client,
        model: ModelRequest,
        open: bool,
        by: Duration,
        now: Duration,
    ) -> Result<Transfer<'w>, Box<Rejected>> {
        let role = client.role;
        let caller = client.caller;
        let spent = self.budgets.get(&role).map(Budget::spent);
        let admission = |index| {
            if !open {
                return Admission::Ended;
            }
            let allowed = spent
                .as_ref()
                .map_or(Admission::Open, |spent| spent.admission(index));
            if matches!(allowed, Admission::Open) && self.failures.refused(caller, index) {
                Admission::KeyRefused
            } else {
                allowed
            }
        };
        let transfer = Transfer::start(
            &self.tables[&role].entries,
            model,
            admission,
            by,
            &mut client.capture.at(now),
        );
        self.recordings.start(client.number, &mut client.capture);
        transfer
    }

    fn refuse(&mut self, number: u64, index: usize, core: &Core<'_>) -> Result<(), String> {
        let client = &self
            .active
            .get(&number)
            .ok_or("missing refused model exchange")?
            .client;
        let name = &self.tables[&client.role].names[index].0;
        let locked = client.owner.is_some_and(|agent| core.output_locked(agent));
        self.failures
            .refuse(client.caller, client.owner, index, name, locked);
        Ok(())
    }

    fn answer(
        &mut self,
        client: Client,
        index: Option<usize>,
        answer: Answer,
        core: &Core<'_>,
        now: Duration,
        entries: &mut Vec<Entry>,
    ) {
        let Client {
            number,
            caller,
            role,
            owner,
            capture,
            slot,
            request,
        } = client;
        let taken = index.map(|index| {
            let (name, api) = &self.tables[&role].names[index];
            if let Some(budget) = self.budgets.get_mut(&role) {
                budget.add(*api, &answer);
            }
            let locked = owner.is_some_and(|agent| core.output_locked(agent));
            // A cut can be the first time we parse an already received refusal.
            if matches!(
                answer,
                Answer::Refused {
                    key_refused: true,
                    ..
                }
            ) {
                self.failures.refuse(caller, owner, index, name, locked);
            }
            if core.model_requests_allowed(caller, now) && !locked {
                self.failures.answered(caller, number, name, &answer);
            }
            (name.clone(), *api)
        });
        if let Caller::Job(job) = caller
            && matches!(
                answer,
                Answer::Barred {
                    bar: Bar::Budget,
                    ..
                }
            )
        {
            *self.over.entry(job).or_default() += 1;
        }
        let answered = ModelAnswer {
            taken,
            answer,
            kept: serde_json::json!({}),
            first: capture.first,
            ended: now,
        };
        let finished = Finished {
            number,
            caller,
            slot,
            request,
            answered: Box::new(answered),
        };
        self.recordings
            .finish(finished, capture, entries, &mut self.ended);
    }

    fn record_data(&mut self, io: &mut dyn Io, number: u64) -> Result<(), String> {
        let exchange = self
            .active
            .get_mut(&number)
            .ok_or("unknown model exchange")?;
        let bytes = &mut exchange.client.capture.response;
        if !bytes.is_empty() {
            self.recordings.data(number, std::mem::take(bytes));
            exchange.wait = match exchange.wait {
                Wait::Downstream => Wait::RecordingAndDownstream,
                Wait::Ready => Wait::Recording,
                _ => unreachable!("only a ready stream can produce model data"),
            };
        }
        if exchange.wait != Wait::Ready {
            io.upstream_watch(number, None)
                .context("pausing a model upstream")?;
        }
        Ok(())
    }
}

impl Owner<'_> {
    pub(super) fn recorded_models(
        &mut self,
        io: &mut dyn Io,
        ends: impl Iterator<Item = (u64, u32)>,
    ) -> Result<(), String> {
        for (id, request) in ends {
            if let Some(slot) = self.slots.get_mut(&id)
                && !matches!(slot.stage, Stage::Deleting | Stage::AwaitingPublication)
            {
                slot.session.recorded(request);
                slot.interest(io, id)?;
            }
        }
        Ok(())
    }

    pub(super) fn start_model(
        &mut self,
        io: &mut dyn Io,
        id: u64,
        request: u32,
        model: ModelRequest,
        at: Duration,
    ) -> Result<(), String> {
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(());
        };
        if matches!(
            slot.stage,
            Stage::Cancelled | Stage::Deleting | Stage::AwaitingPublication
        ) {
            return Ok(());
        }
        let (caller, owner, by) = match slot.which {
            Which::Agent(agent) => (Caller::Agent(agent), Some(agent), self.core.phase_due()),
            Which::Call(job, ..) => (Caller::Job(job), slot.owner, slot.by),
            _ => return Err("unknown model caller".into()),
        };
        let role = slot.which.role();
        let routing = &mut self.routing;
        let number = routing.next;
        routing.next += 1;
        let mut client = Client {
            slot: id,
            request,
            caller,
            number,
            role,
            owner,
            capture: routing.recordings.open(),
        };
        let open = matches!(
            slot.stage,
            Stage::Agent
                | Stage::Launching {
                    retiring: false,
                    ..
                }
                | Stage::Running(_)
        ) && self.core.model_requests_allowed(caller, at)
            && self.core.model_requests_allowed(caller, io.now());
        let transfer = match routing.start(&mut client, model, open, by, io.now()) {
            Ok(transfer) => transfer,
            Err(rejected) => {
                let index = rejected.entry;
                let answer = reject(&mut slot.session, request, *rejected)?;
                routing.answer(
                    client,
                    index,
                    answer,
                    &self.core,
                    io.now(),
                    &mut self.entries,
                );
                return slot.interest(io, id);
            }
        };
        let endpoint = endpoint(&transfer)?;
        self.entries
            .push(Entry::ModelRequestStarted((caller, number), io.now()));
        let wait = match io.upstream_open(number, &endpoint, by) {
            Ok(()) => Wait::Upstream,
            Err(error) => Wait::failed(error.kind()),
        };
        routing.active.insert(
            number,
            Exchange {
                client,
                transfer,
                wait,
            },
        );
        Ok(())
    }

    pub(super) fn advance_models(
        &mut self,
        io: &mut dyn Io,
        now: Duration,
        due: &mut Vec<u64>,
    ) -> Result<(), String> {
        for (&number, exchange) in &self.routing.active {
            if matches!(exchange.wait, Wait::Ready | Wait::Failed(_))
                || now >= exchange.transfer.deadline()
                || !self
                    .core
                    .model_requests_allowed(exchange.client.caller, now)
            {
                due.push(number);
            }
        }
        for number in due.drain(..) {
            self.advance_model(io, number, false)?;
        }
        Ok(())
    }

    // A closed session cannot consume a final frame. Still account every
    // response and release its upstream before forgetting the caller.
    pub(super) fn abandon_models(
        &mut self,
        io: &mut dyn Io,
        slot: Option<u64>,
        cause: Cut,
    ) -> Result<(), String> {
        let abandoned = self
            .routing
            .active
            .extract_if(.., |_, exchange| {
                slot.is_none_or(|slot| slot == exchange.client.slot)
            })
            .collect::<Vec<_>>();
        let mut result = Ok(());
        for (number, mut exchange) in abandoned {
            let index = exchange.transfer.entry();
            let answer = match exchange
                .transfer
                .stop(cause, &mut exchange.client.capture.at(io.now()))
            {
                Action::End(answer) => answer,
                Action::Reject(refusal) => refusal.answer,
                _ => return Err("the model exchange did not stop".into()),
            };
            result = crate::failed_also(
                result,
                io.upstream_close(number)
                    .context("closing a model upstream"),
            );
            self.routing.answer(
                exchange.client,
                Some(index),
                answer,
                &self.core,
                io.now(),
                &mut self.entries,
            );
        }
        result
    }

    pub(super) fn end_models(&mut self, io: &mut dyn Io, slot: u64) -> Result<(), String> {
        let stopped = self
            .routing
            .active
            .iter()
            .filter_map(|(&number, exchange)| (exchange.client.slot == slot).then_some(number))
            .collect::<Vec<_>>();
        for number in stopped {
            self.advance_model(io, number, true)?;
        }
        Ok(())
    }

    fn advance_model(&mut self, io: &mut dyn Io, number: u64, stopped: bool) -> Result<(), String> {
        let routing = &mut self.routing;
        let exchange = routing
            .active
            .get_mut(&number)
            .ok_or("unknown model exchange")?;
        let client = &exchange.client;
        let id = client.slot;
        let slot = self.slots.get_mut(&id).ok_or("missing model client")?;
        let now = io.now();
        let cancelled = stopped || !self.core.model_requests_allowed(client.caller, now);
        let index = exchange.transfer.entry();
        let request = client.request;
        let action = exchange.action(now, cancelled);
        let answer = match action {
            Action::Write(bytes) => {
                let written = io.upstream_write(number, bytes);
                return exchange.written(io, written);
            }
            Action::Read(limit) => return exchange.read(io, limit, Interest::Read),
            Action::Again => return routing.record_data(io, number),
            Action::KeyRefused => {
                routing.refuse(number, index, &self.core)?;
                return routing.record_data(io, number);
            }
            Action::Head(head, prefix) => exchange.head(&mut slot.session, head, &prefix, now)?,
            Action::Data(bytes) => {
                slot.session.model_data(request, bytes, Some(number))?;
                None
            }
            Action::End(answer) => {
                slot.session.model_end(
                    request,
                    matches!(answer, Answer::Forwarded { cut: Some(_), .. }),
                )?;
                Some(answer)
            }
            Action::Reject(rejected) => Some(reject(&mut slot.session, request, *rejected)?),
        };
        if let Some(answer) = answer {
            io.upstream_close(number)
                .context("closing a model upstream")?;
            let exchange = routing
                .active
                .remove(&number)
                .ok_or("missing model exchange")?;
            routing.answer(
                exchange.client,
                Some(index),
                answer,
                &self.core,
                io.now(),
                &mut self.entries,
            );
        } else {
            exchange.wait = Wait::Downstream;
            routing.record_data(io, number)?;
        }
        slot.interest(io, id)
    }
}

impl Exchange<'_> {
    fn action(&mut self, now: Duration, cancelled: bool) -> Action<'_> {
        let capture = &mut self.client.capture.at(now);
        if now < self.transfer.deadline() {
            if cancelled {
                return self.transfer.stop(Cut::Cancelled, capture);
            }
            if let Wait::Failed(cause) = self.wait {
                return self.transfer.stop(cause, capture);
            }
        }
        self.transfer.step(now, capture)
    }
    fn written(&mut self, io: &mut dyn Io, written: io::Result<usize>) -> Result<(), String> {
        match written {
            Ok(0) => self.wait = Wait::Failed(Cut::Upstream),
            Ok(n) => {
                self.transfer.written(io.now(), n);
                self.wait = Wait::Ready;
            }
            Err(why) if pending(&why) => {
                // The server can refuse a request while its body is still uploading.
                let limit = self.transfer.read_limit();
                self.read(io, limit, Interest::Both)?;
            }
            Err(error) => self.wait = Wait::failed(error.kind()),
        }
        Ok(())
    }

    fn head(
        &mut self,
        session: &mut Session,
        head: route::stream::Head,
        prefix: &[u8],
        now: Duration,
    ) -> Result<Option<Answer>, String> {
        let number = self.client.number;
        let request = self.client.request;
        let resume = prefix.is_empty().then_some(number);
        if session
            .model_head(request, head.status, head.headers, resume)
            .is_err()
        {
            // A legal HTTP head can exceed the gateway's encoded frame limit.
            session.model_end(request, true)?;
            let Action::End(answer) = self
                .transfer
                .stop(Cut::Downstream, &mut self.client.capture.at(now))
            else {
                return Err("no upstream response to cut".into());
            };
            return Ok(Some(answer));
        }
        if !prefix.is_empty() {
            session.model_data(request, prefix, Some(number))?;
        }
        Ok(None)
    }

    fn read(&mut self, io: &mut dyn Io, limit: usize, interest: Interest) -> Result<(), String> {
        let mut bytes = [0; 16 * 1024];
        let limit = limit.min(bytes.len());
        let number = self.client.number;
        match io.upstream_read(number, &mut bytes[..limit]) {
            Ok(n) => {
                let at = io.now();
                if n != 0 {
                    self.client.capture.arrival = Some(at);
                }
                self.transfer.received(at, &bytes[..n]);
                self.wait = Wait::Ready;
            }
            Err(why) if pending(&why) => {
                io.upstream_watch(number, Some(interest))
                    .context("watching a model upstream")?;
                self.wait = Wait::Upstream;
            }
            Err(error) => self.wait = Wait::failed(error.kind()),
        }
        Ok(())
    }
}

fn pending(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn reject(session: &mut Session, request: u32, rejected: Rejected) -> Result<Answer, String> {
    let Rejected {
        entry: _,
        head,
        body,
        answer,
    } = rejected;
    session.model_head(request, head.status, head.headers, None)?;
    if !body.is_empty() {
        session.model_data(request, &body, None)?;
    }
    session.model_end(request, false)?;
    Ok(answer)
}

fn endpoint(transfer: &Transfer<'_>) -> Result<Endpoint, String> {
    let uri = transfer.endpoint();
    let secure = uri.scheme_str() == Some("https");
    Ok(Endpoint {
        host: uri.host().ok_or("an upstream URL has no host")?.to_owned(),
        port: uri.port_u16().unwrap_or(if secure { 443 } else { 80 }),
        secure,
    })
}
