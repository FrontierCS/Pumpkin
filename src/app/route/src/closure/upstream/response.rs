use std::io;
use std::time::Duration;

use schema::ir::ModelName;

use super::Closed;
use crate::usage::Scan;
use crate::{Answer, Cut, Keep, ReadIdle};

/// A forwarded HTTP response, accumulated as its body arrives.
pub struct ResponseBody {
    model: ModelName,
    stream: bool,
    pub status: u16,
    request_id: Option<String>,
    scan: Scan,
    read_idle: ReadIdle,
    by: Duration,
}

impl ResponseBody {
    pub fn new(
        closed: &Closed<'_>,
        status: u16,
        request_id: Option<String>,
        read_idle: ReadIdle,
        by: Duration,
    ) -> Self {
        Self {
            model: closed.model().clone(),
            stream: closed.stream(),
            status,
            request_id,
            scan: closed.scan(),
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
pub struct BodyEnd(pub Option<Cut>);

impl ResponseBody {
    /// Accepts decoded HTTP body bytes. An empty slice is the end of the HTTP body.
    pub fn received<'b>(
        &mut self,
        now: impl FnOnce() -> Duration,
        cancelled: impl FnOnce() -> bool,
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
        if let Some(cut) = Cut::preempted(now(), self.by, cancelled()) {
            return BodyStep::End(BodyEnd(Some(cut)));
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
