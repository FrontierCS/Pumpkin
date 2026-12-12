use std::io;
use std::time::Duration;

use schema::ir::ModelName;

use crate::usage::Scan;
use crate::{Answer, Closed, Cut, Keep, ReadIdle, ReadWait};

/// A forwarded HTTP response, accumulated as its body arrives.
pub struct ResponseBody {
    model: ModelName,
    stream: bool,
    pub(super) status: u16,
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
        ReadWait::new(
            now,
            ureq::unversioned::transport::NextTimeout {
                after: self.by.saturating_sub(now).into(),
                per_read: Some(self.read_idle.duration().into()),
                ..Default::default()
            },
        )
    }

    pub(super) fn preempted(&self, now: Duration, cancelled: bool) -> Option<BodyEnd> {
        if cancelled {
            Some(BodyEnd(Some(Cut::Cancelled)))
        } else if now >= self.by {
            Some(BodyEnd(Some(Cut::Deadline)))
        } else {
            None
        }
    }

    /// Accepts decoded HTTP body bytes. An empty slice is the end of the HTTP body.
    pub fn received<'b>(
        &mut self,
        now: Duration,
        cancelled: bool,
        read: io::Result<&'b [u8]>,
        keep: &dyn Keep,
    ) -> BodyStep<'b> {
        // A route can close after a read completed. The provider may still bill these bytes.
        if let Ok(bytes) = read
            && !bytes.is_empty()
        {
            let began = self.scan.feed(bytes);
            keep.response(bytes);
            if began {
                keep.first_output();
            }
        }
        if let Some(end) = self.preempted(now, cancelled) {
            return BodyStep::End(end);
        }
        match read {
            Ok([]) => BodyStep::End(BodyEnd(None)),
            Ok(bytes) => BodyStep::Deliver(bytes),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => BodyStep::Wait,
            Err(error) => BodyStep::End(BodyEnd(Some(Cut::read(&error.into(), self.read_idle)))),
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
