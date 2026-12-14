//! One model exchange. Its owner supplies time and transports bytes in both directions.

use std::mem;
use std::time::Duration;

use gateway::ModelRequest;
use http_client::http::{HeaderMap, Request, Uri};
use http_client::{Exchange, Step};

use super::{
    Admission, Answer, Closed, Cut, MAX_KEY_REFUSAL_BYTES, MAX_REASON_BYTES, Refusal, Route,
    Selected, Upstream, WRITE_TIMEOUT, reason, request_id, returned, select, unanswered,
};
use crate::Keep;
use crate::usage::Scan;

pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

pub struct Rejected {
    pub entry: Option<usize>,
    pub head: Head,
    pub body: Vec<u8>,
    pub answer: Answer,
}

pub enum Action<'a> {
    Write(&'a [u8]),
    Read(usize),
    Again,
    KeyRefused,
    Head(Head, Vec<u8>),
    Data(&'a [u8]),
    /// A cut can carry usage even if the client never received the head.
    End(Answer),
    Reject(Box<Rejected>),
}

pub struct Transfer<'a> {
    selected: Selected<'a>,
    wire: Exchange,
    response: Response,
    by: Duration,
    waiting: Waiting,
}

enum Waiting {
    Ready,
    Reading(Duration),
    Writing(Duration),
}

enum Response {
    Opening,
    Checking {
        headers: HeaderMap,
        bytes: Vec<u8>,
    },
    Forwarding {
        status: u16,
        request_id: Option<String>,
        scan: Scan,
    },
    Replacing {
        status: u16,
        request_id: Option<String>,
        refusal: fn(&str) -> Refusal,
        opening: Vec<u8>,
    },
    Finished,
}

impl<'a> Transfer<'a> {
    /// Apply the route and budget before asking the owner for a connection.
    pub fn start<'b>(
        entries: &'a [(Route, Upstream)],
        mut request: ModelRequest,
        admission: impl FnOnce(usize) -> Admission<'b>,
        by: Duration,
        keep: &mut dyn Keep,
    ) -> Result<Self, Box<Rejected>> {
        let mut selected = select(entries, &mut request, admission).map_err(|blocked| {
            let head = blocked.refusal.head();
            let body = blocked.refusal.body(blocked.api).into_bytes();
            keep.request(&request.body, None);
            keep.response(&body);
            Box::new(Rejected {
                entry: blocked.index,
                head,
                body,
                answer: blocked.refusal.barred(blocked.bar),
            })
        })?;
        let Selected {
            index,
            upstream,
            closed,
        } = &mut selected;
        keep.dropped_headers(closed.take_dropped_headers());
        keep.request(closed.body(), Some(closed.apart()));
        let wire = prepare(upstream, closed).map_err(|why| {
            keep.response(why.body(closed.route().api()).as_bytes());
            Box::new(Rejected {
                entry: Some(*index),
                head: why.head(),
                body: why.body(closed.route().api()).into_bytes(),
                answer: why.answered(closed, None, None, None),
            })
        })?;
        Ok(Self {
            selected,
            wire,
            response: Response::Opening,
            by,
            waiting: Waiting::Ready,
        })
    }

    pub fn entry(&self) -> usize {
        self.selected.index
    }

    pub fn endpoint(&self) -> &Uri {
        &self.selected.upstream.url
    }

    /// While a client holds up delivery there is no outstanding upstream read.
    /// Only the overall deadline can expire during that wait.
    pub fn deadline(&self) -> Duration {
        match self.waiting {
            Waiting::Ready => self.by,
            Waiting::Reading(at) | Waiting::Writing(at) => self.by.min(at),
        }
    }

    fn expired(&self, now: Duration) -> Option<Cut> {
        let upstream = self.selected.upstream;
        if now >= self.by {
            return Some(Cut::Deadline);
        }
        match self.waiting {
            Waiting::Reading(at) if now >= at => Some(Cut::IdleRead {
                seconds: upstream.read_idle.0,
            }),
            Waiting::Writing(at) if now >= at => Some(Cut::Deadline),
            _ => None,
        }
    }

    /// Call after a successful write, including a short write.
    pub fn written(&mut self, now: Duration, n: usize) {
        if n != 0 && self.expired(now).is_none() {
            self.wire.written(n);
            self.waiting = Waiting::Ready;
        }
    }

    pub fn read_limit(&self) -> usize {
        self.wire.read_limit()
    }

    /// Pass an empty slice only on EOF. A spurious wakeup never resets the idle timer.
    pub fn received(&mut self, now: Duration, bytes: &[u8]) {
        if self.expired(now).is_none() {
            self.wire.received(bytes);
            if matches!(self.waiting, Waiting::Reading(_)) {
                self.waiting = Waiting::Ready;
            }
        }
    }

    /// Consume each response frame before requesting the next one. An End or
    /// Reject terminates the exchange.
    pub fn step(&mut self, now: Duration, keep: &mut dyn Keep) -> Action<'_> {
        if let Some(cause) = self.expired(now) {
            return self.cut(cause, keep);
        }
        let upstream = self.selected.upstream;
        let step = match self.wire.step() {
            Err(_) => {
                return self
                    .response
                    .finish(&self.selected, Some(Cut::Upstream), keep);
            }
            Ok(Step::Write(bytes)) => {
                if !matches!(self.waiting, Waiting::Writing(_)) {
                    self.waiting = Waiting::Writing(now.saturating_add(WRITE_TIMEOUT));
                }
                return Action::Write(bytes);
            }
            Ok(Step::Read(limit)) => {
                if !matches!(self.waiting, Waiting::Reading(_)) {
                    self.waiting =
                        Waiting::Reading(now.saturating_add(upstream.read_idle.duration()));
                }
                return Action::Read(limit);
            }
            Ok(step) => step,
        };
        self.waiting = Waiting::Ready;
        self.response.consume(step, &self.selected, keep)
    }

    /// Stop an in-flight exchange on transport failure or cancellation.
    pub fn stop(&mut self, why: Cut, keep: &mut dyn Keep) -> Action<'static> {
        self.cut(why, keep)
    }

    fn cut(&mut self, why: Cut, keep: &mut dyn Keep) -> Action<'static> {
        // The provider can bill usage that arrived before the cut but hasn't reached
        // the client. Drain only the codec's bounded input, batching even tiny chunks
        // into one record write.
        let mut tail = Vec::new();
        let complete = loop {
            match self.wire.step() {
                Ok(head @ Step::Head(_)) => {
                    self.response.consume(head, &self.selected, keep);
                }
                Ok(Step::Data(data)) => tail.extend_from_slice(data),
                step => break matches!(step, Ok(Step::Complete)),
            }
        };
        if !tail.is_empty() {
            self.response.record(&tail, keep);
        }
        if complete && matches!(self.response, Response::Checking { .. }) {
            self.response.consume(Step::Complete, &self.selected, keep);
        }
        self.response.finish(&self.selected, Some(why), keep)
    }
}

fn prepare(upstream: &Upstream, closed: &mut Closed<'_>) -> Result<Exchange, Refusal> {
    let url = upstream.url(closed)?;
    let mut call = Request::post(url);
    for (name, value) in closed.headers() {
        call = call.header(name, value);
    }
    let (name, key) = &upstream.authorization;
    let request = call
        .header(name, key)
        .body(closed.take_body())
        .map_err(|_| unanswered(false))?;
    Exchange::new(request).map_err(|_| unanswered(false))
}

impl Response {
    fn consume<'a>(
        &mut self,
        step: Step<'a>,
        selected: &Selected<'_>,
        keep: &mut dyn Keep,
    ) -> Action<'a> {
        match step {
            Step::Head(head) => {
                let status = head.status().as_u16();
                let (head, ()) = head.into_parts();
                if status == 400 && selected.upstream.refuses_key.is_some() {
                    *self = Self::Checking {
                        headers: head.headers,
                        bytes: Vec::new(),
                    };
                    return Action::Again;
                }
                return self.open(selected, status, &head.headers, Vec::new(), keep);
            }
            Step::Data(data) => {
                self.record(data, keep);
                match self {
                    Self::Forwarding { .. } => return Action::Data(data),
                    Self::Checking { bytes, .. } if bytes.len() >= MAX_KEY_REFUSAL_BYTES => {}
                    _ => return Action::Again,
                }
            }
            Step::Complete => {}
            _ => unreachable!("the caller handles transport readiness"),
        }
        if let Self::Checking { headers, bytes } = self {
            let headers = mem::take(headers);
            let bytes = mem::take(bytes);
            return self.open(selected, 400, &headers, bytes, keep);
        }
        self.finish(selected, None, keep)
    }

    fn record(&mut self, data: &[u8], keep: &mut dyn Keep) {
        match self {
            Self::Forwarding { scan, .. } => {
                let began = scan.feed(data);
                keep.response(data);
                if began {
                    keep.first_output();
                }
            }
            Self::Replacing { opening, .. } => {
                keep.response(data);
                remember(opening, data);
            }
            Self::Checking { bytes, .. } => bytes.extend_from_slice(data),
            _ => unreachable!("the codec delivers a head before the first body bytes"),
        }
    }

    fn open(
        &mut self,
        selected: &Selected<'_>,
        status: u16,
        headers: &HeaderMap,
        prefix: Vec<u8>,
        keep: &mut dyn Keep,
    ) -> Action<'static> {
        let upstream = selected.upstream;
        let closed = &selected.closed;
        let request_id = request_id(headers);
        let inspected = &prefix[..MAX_KEY_REFUSAL_BYTES.min(prefix.len())];
        let key_refused =
            status == 400 && upstream.refuses_key.is_some_and(|check| check(inspected));
        if let Some(refusal) = Upstream::refusal(status, key_refused, headers) {
            let mut opening = Vec::new();
            if !prefix.is_empty() {
                keep.response(&prefix);
                remember(&mut opening, &prefix);
            }
            *self = Self::Replacing {
                status,
                request_id,
                refusal,
                opening,
            };
            if key_refused || status == 401 {
                Action::KeyRefused
            } else {
                Action::Again
            }
        } else {
            *self = Self::Forwarding {
                status,
                request_id,
                scan: closed.scan(),
            };
            if !prefix.is_empty() {
                self.record(&prefix, keep);
            }
            Action::Head(
                Head {
                    status,
                    headers: returned(headers, closed),
                },
                prefix,
            )
        }
    }

    fn finish(
        &mut self,
        selected: &Selected<'_>,
        cause: Option<Cut>,
        keep: &mut dyn Keep,
    ) -> Action<'static> {
        let closed = &selected.closed;
        let (refused, answer) = match mem::replace(self, Self::Finished) {
            Self::Forwarding {
                status,
                request_id,
                scan,
            } => return Action::End(forwarded(closed, status, request_id, scan, cause)),
            Self::Replacing {
                status,
                request_id,
                refusal,
                opening,
            } => {
                let prefix = &opening[..MAX_REASON_BYTES.min(opening.len())];
                let refusal = refusal(&reason(
                    prefix,
                    opening.len() > MAX_REASON_BYTES || cause.is_some(),
                ));
                let answer = refusal.answered(closed, Some(status), request_id, cause);
                (refusal, answer)
            }
            Self::Opening if cause == Some(Cut::Cancelled) => (
                Refusal::ended(),
                Answer::Abandoned {
                    model: closed.model().clone(),
                    stream: closed.stream(),
                },
            ),
            Self::Opening => {
                let refusal =
                    unanswered(matches!(cause, Some(Cut::IdleRead { .. } | Cut::Deadline)));
                let answer = refusal.answered(closed, None, None, cause);
                keep.response(refusal.body(closed.route().api()).as_bytes());
                (refusal, answer)
            }
            Self::Checking { headers, bytes } => {
                keep.response(&bytes);
                let refusal = if cause == Some(Cut::Cancelled) {
                    Refusal::ended()
                } else {
                    unanswered(matches!(cause, Some(Cut::IdleRead { .. } | Cut::Deadline)))
                };
                let answer = refusal.answered(closed, Some(400), request_id(&headers), cause);
                (refusal, answer)
            }
            Self::Finished => unreachable!("an exchange has only one terminal action"),
        };
        Action::Reject(Box::new(Rejected {
            entry: Some(selected.index),
            head: refused.head(),
            body: refused.body(closed.route().api()).into_bytes(),
            answer,
        }))
    }
}

fn forwarded(
    closed: &Closed<'_>,
    status: u16,
    request_id: Option<String>,
    scan: Scan,
    cut: Option<Cut>,
) -> Answer {
    let (usage, failed) = scan.finish();
    Answer::Forwarded {
        cut,
        model: closed.model().clone(),
        stream: closed.stream(),
        status,
        request_id,
        usage,
        failed,
    }
}

// Retain a single extra byte to tell a full prefix from a truncated reason.
fn remember(opening: &mut Vec<u8>, data: &[u8]) {
    let space = MAX_REASON_BYTES + 1 - opening.len();
    opening.extend_from_slice(&data[..space.min(data.len())]);
}
