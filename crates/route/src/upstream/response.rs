use std::io;
use std::time::Duration;

use schema::ir::ModelName;

use crate::usage::Scan;
use crate::{Answer, Closed, Cut, Keep, ReadIdle, ReadWait};

/// A forwarded HTTP response, accumulated as its body arrives.
pub struct ResponseBody {
    model: ModelName,
    stream: bool,
    status: u16,
    request_id: Option<String>,
    scan: Scan,
    read_idle: ReadIdle,
    by: Duration,
}

impl Closed<'_> {
    pub fn response(
        &self,
        status: u16,
        request_id: Option<String>,
        read_idle: ReadIdle,
        by: Duration,
    ) -> ResponseBody {
        ResponseBody {
            model: self.model().clone(),
            stream: self.stream(),
            status,
            request_id,
            scan: self.scan(),
            read_idle,
            by,
        }
    }
}

pub enum BodyStep<'a> {
    Wait,
    Deliver(&'a [u8]),
    End(BodyEnd),
}

#[derive(Clone, Copy)]
pub struct BodyEnd(pub(super) Option<Cut>);

impl ResponseBody {
    pub fn waiting(&self, now: Duration) -> ReadWait {
        self.read_idle.waiting(now, self.by)
    }

    pub fn preempted(&self, now: Duration, cancelled: bool) -> Option<BodyEnd> {
        if cancelled {
            Some(BodyEnd(Some(Cut::Cancelled)))
        } else if now >= self.by {
            Some(BodyEnd(Some(Cut::Deadline)))
        } else {
            None
        }
    }

    /// Accepts one transport read. An empty slice is the end of the HTTP body.
    pub fn received<'b>(
        &mut self,
        now: Duration,
        cancelled: bool,
        read: io::Result<&'b [u8]>,
        keep: &dyn Keep,
    ) -> BodyStep<'b> {
        if let Some(end) = self.preempted(now, cancelled) {
            return BodyStep::End(end);
        }
        match read {
            Ok([]) => BodyStep::End(BodyEnd(None)),
            Ok(bytes) => {
                let began = self.scan.feed(bytes);
                keep.response(bytes);
                if began {
                    keep.first_output();
                }
                BodyStep::Deliver(bytes)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => BodyStep::Wait,
            Err(error) => BodyStep::End(BodyEnd(Some(match ureq::Error::from(error) {
                ureq::Error::Timeout(ureq::Timeout::PerRead) => Cut::IdleRead {
                    seconds: self.read_idle.0,
                },
                ureq::Error::Timeout(ureq::Timeout::Global) => Cut::Deadline,
                _ => Cut::Upstream,
            }))),
        }
    }

    pub fn finish(self, end: BodyEnd) -> Answer {
        let (usage, failed) = self.scan.finish();
        match end.0 {
            None => Answer::Forwarded {
                model: self.model,
                stream: self.stream,
                status: self.status,
                request_id: self.request_id,
                usage,
                failed,
            },
            Some(reason) => Answer::Cut {
                model: self.model,
                stream: self.stream,
                status: self.status,
                request_id: self.request_id,
                usage,
                failed,
                reason,
            },
        }
    }
}
