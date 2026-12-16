//! Model files are best effort. Only acknowledge bytes the recorder confirmed,
//! even when its last operation may have succeeded before losing the reply.

use std::collections::VecDeque;

use decision::Caller;
use schema::sandbox::MAX_MODEL_REQUESTS_IN_FLIGHT;
use schema::workflow::Workflow;

use super::{Entry, Io, ModelAnswer, Routing, Wait, model};
use crate::execution::Shutdown;

pub(super) struct Recordings {
    remaining: usize,
    queue: VecDeque<Write>,
    active: Option<Pending>,
    bytes: u64,
    peak: u64,
    stopped: Option<String>,
}

struct Write {
    request: model::Request,
    receipt: Receipt,
}

struct Pending {
    receipt: Receipt,
    bytes: u64,
}

enum Receipt {
    Started,
    Data(u64),
    End(Finished),
}

pub(super) struct Finished {
    pub(super) number: u64,
    pub(super) caller: Caller,
    pub(super) slot: u64,
    pub(super) request: u32,
    pub(super) answered: Box<ModelAnswer>,
}

impl Recordings {
    pub(super) fn new(workflow: &Workflow) -> Self {
        // A disconnected session can free its role before storage finishes.
        // Bound all retained requests, including those earlier sessions.
        let slots = workflow
            .capacity()
            .phases()
            .into_iter()
            .map(|phase| {
                phase
                    .iter()
                    .filter(|(role, _)| workflow.model(**role).is_some())
                    .fold(0usize, |total, (_, count)| {
                        total.saturating_add(count.get() as usize)
                    })
            })
            .max()
            .unwrap_or(0);
        Self {
            remaining: slots.saturating_mul(MAX_MODEL_REQUESTS_IN_FLIGHT),
            queue: VecDeque::new(),
            active: None,
            bytes: 0,
            peak: 0,
            stopped: None,
        }
    }

    fn push(&mut self, write: Write) {
        self.bytes += write.request.task.bytes();
        self.peak = self.peak.max(self.bytes);
        self.queue.push_back(write);
    }

    pub(super) fn open(&mut self) -> model::Capture {
        let available = self.remaining != 0 && self.stopped.is_none();
        if available {
            self.remaining -= 1;
        }
        model::Capture::new(available)
    }

    pub(super) fn start(&mut self, number: u64, capture: &mut model::Capture) {
        if let Some(body) = capture.request.take() {
            self.push(Write {
                request: model::Request {
                    number,
                    task: model::Task::Start(body),
                },
                receipt: Receipt::Started,
            });
        }
    }

    pub(super) fn data(&mut self, number: u64, bytes: Vec<u8>) {
        self.push(Write {
            request: model::Request {
                number,
                task: model::Task::Data(bytes),
            },
            receipt: Receipt::Data(number),
        });
    }

    pub(super) fn finish(
        &mut self,
        end: Finished,
        capture: model::Capture,
        entries: &mut Vec<Entry>,
        ended: &mut Vec<(u64, u32)>,
    ) {
        if capture.enabled {
            if !capture.response.is_empty() {
                self.data(end.number, capture.response);
            }
            self.push(Write {
                request: model::Request {
                    number: end.number,
                    task: model::Task::Finish,
                },
                receipt: Receipt::End(end),
            });
        } else {
            let reason = self
                .stopped
                .as_deref()
                .unwrap_or("the model recorder is full");
            end.record(entries, ended, [reason.to_owned()]);
        }
    }
}

impl Finished {
    fn record(
        self,
        entries: &mut Vec<Entry>,
        ended: &mut Vec<(u64, u32)>,
        notes: impl IntoIterator<Item = String>,
    ) {
        let number = self.number;
        ended.push((self.slot, self.request));
        entries.push(Entry::ModelAnswered((self.caller, number), self.answered));
        entries.extend(
            notes
                .into_iter()
                .map(|why| Entry::Note(format!("model request {number} wasn't kept whole: {why}"))),
        );
    }
}

impl Routing<'_> {
    pub(in crate::execution) fn peak_model_bytes(&self) -> u64 {
        self.recordings.peak
    }

    pub(in crate::execution) fn captures_idle(&self) -> bool {
        self.recordings.active.is_none() && self.recordings.queue.is_empty()
    }

    pub(in crate::execution) fn start_captures(
        &mut self,
        io: &mut dyn Io,
        entries: &mut Vec<Entry>,
    ) {
        while self.recordings.active.is_none()
            && let Some(write) = self.recordings.queue.pop_front()
        {
            self.recordings.active = Some(Pending {
                receipt: write.receipt,
                bytes: write.request.task.bytes(),
            });
            let done = match &self.recordings.stopped {
                Some(why) => Err(why.clone()),
                None => io.capture(write.request),
            };
            match done {
                Ok(None) => return,
                Ok(Some(done)) => self.captured(Ok(done), entries),
                Err(why) => self.captured(Err(why), entries),
            }
        }
    }

    pub(in crate::execution) fn captured(
        &mut self,
        result: Result<model::Completion, String>,
        entries: &mut Vec<Entry>,
    ) {
        if let Err(why) = &result
            && self.recordings.stopped.is_none()
        {
            self.recordings.stopped = Some(why.clone());
            for exchange in self.active.values_mut() {
                exchange.client.capture.enabled = false;
            }
        }
        let Some(Pending { receipt, bytes }) = self.recordings.active.take() else {
            unreachable!("the poller only receives a submitted model write")
        };
        self.recordings.bytes -= bytes;
        match receipt {
            Receipt::Started => {}
            Receipt::Data(number) => {
                // A cancellation or deadline may have already stopped this stream.
                if let Some(exchange) = self.active.get_mut(&number) {
                    exchange.wait = match exchange.wait {
                        Wait::Recording => Wait::Ready,
                        Wait::RecordingAndDownstream => Wait::Downstream,
                        Wait::Failed(cause) => Wait::Failed(cause),
                        _ => unreachable!("each exchange waits for its last write"),
                    };
                }
            }
            Receipt::End(mut end) => {
                self.recordings.remaining += 1;
                let notes = match result {
                    Ok(model::Completion::Finished { kept, notes }) => {
                        end.answered.kept = kept;
                        notes
                    }
                    Err(why) => vec![why],
                    Ok(model::Completion::Written) => {
                        unreachable!("an exchange ends with its record")
                    }
                };
                end.record(entries, &mut self.ended, notes);
            }
        }
    }

    pub(in crate::execution) fn finish_captures(
        &mut self,
        io: &mut dyn Shutdown,
        entries: &mut Vec<Entry>,
    ) -> bool {
        self.start_captures(io, entries);
        while self.recordings.active.is_some() {
            match io.finish_capture() {
                Ok(None) => return false,
                Ok(Some(done)) => self.captured(Ok(done), entries),
                Err(why) => self.captured(Err(why), entries),
            }
            self.start_captures(io, entries);
        }
        true
    }
}
