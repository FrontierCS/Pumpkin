use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use stdx::Deadline;

use super::{
    FrameHeader, H2Conn, H2Error, Interest, LOCAL_MAX_FRAME_SIZE, ReadBuf, ReadProgress, Stream,
    StreamEvent, frame,
};

impl AsFd for H2Conn<UnixStream> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl Stream for UnixStream {
    type Deadline = Deadline;

    fn remaining(&self, deadline: Deadline) -> Option<Duration> {
        deadline.remaining()
    }

    fn wait(&mut self, interest: Interest, deadline: Deadline) -> Result<(), H2Error> {
        let events = match interest {
            Interest::Read => PollFlags::IN,
            Interest::Write => PollFlags::OUT,
            Interest::Both => PollFlags::IN | PollFlags::OUT,
        };
        let mut polled = [PollFd::new(self, events)];
        loop {
            let timeout = deadline_timespec(deadline)?;
            match event::poll(&mut polled, Some(&timeout)) {
                Ok(0) => return Err(H2Error::TimedOut),
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => {}
                Err(err) => return Err(H2Error::Io(err.into())),
            }
        }
    }
}

pub(crate) fn deadline_timespec(deadline: Deadline) -> Result<Timespec, H2Error> {
    let left = deadline.remaining().ok_or(H2Error::TimedOut)?;
    Ok(duration_to_timespec(left))
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec::try_from(duration).unwrap_or(Timespec {
        tv_sec: i64::MAX,
        tv_nsec: 0,
    })
}

pub(crate) enum SendProgress {
    Complete,
    PeerEnded,
}

impl ReadBuf {
    fn has_complete_frame(&self) -> bool {
        let unread = &self.buf[self.pos..self.end];
        let Some(length) = FrameHeader::peek_length(unread) else {
            return false;
        };
        let max_len = usize::try_from(LOCAL_MAX_FRAME_SIZE).unwrap_or(1 << 20);
        length > max_len || unread.len() >= frame::HEADER_LEN + length
    }
}

impl H2Conn<UnixStream> {
    pub(crate) fn has_buffered_data(&self) -> bool {
        !self.pending_events.is_empty() || self.read.has_complete_frame()
    }

    pub(crate) fn open_stream(
        &mut self,
        header_block: &[u8],
        deadline: Deadline,
    ) -> Result<u32, H2Error> {
        let stream_id = self.queue_headers(header_block)?;
        self.flush(deadline)?;
        Ok(stream_id)
    }

    pub(crate) fn send_data(
        &mut self,
        stream_id: u32,
        mut data: &[u8],
        end_stream: bool,
        deadline: Deadline,
    ) -> Result<SendProgress, H2Error> {
        while !data.is_empty() {
            let queued = self.queue_data(stream_id, data, end_stream)?;
            if queued == 0 {
                if self.wait_for_send_window(stream_id, deadline)? {
                    return Ok(SendProgress::PeerEnded);
                }
            } else {
                self.flush(deadline)?;
                data = &data[queued..];
            }
        }
        Ok(SendProgress::Complete)
    }

    pub(crate) fn next_event_with<E: From<H2Error>>(
        &mut self,
        deadline: Deadline,
        mut on_event: impl FnMut(StreamEvent<&[u8]>) -> Result<(), E>,
    ) -> Result<(), E> {
        loop {
            if self.poll_buffered_event_with(deadline, &mut on_event)? {
                return Ok(());
            }
            self.read_more(
                deadline,
                "peer closed HTTP/2 connection before stream ended",
            )?;
        }
    }

    pub(crate) fn try_fill_read_buf(&mut self) -> Result<ReadProgress, H2Error> {
        self.read.fill(&mut self.stream)
    }

    pub(crate) fn poll_buffered_event_with<E: From<H2Error>>(
        &mut self,
        deadline: Deadline,
        mut on_event: impl FnMut(StreamEvent<&[u8]>) -> Result<(), E>,
    ) -> Result<bool, E> {
        if let Some(event) = self.pending_events.pop_front() {
            match event {
                StreamEvent::Headers {
                    stream_id,
                    headers,
                    end_stream,
                } => on_event(StreamEvent::Headers {
                    stream_id,
                    headers,
                    end_stream,
                })?,
                StreamEvent::Data {
                    stream_id,
                    payload,
                    end_stream,
                } => on_event(StreamEvent::Data {
                    stream_id,
                    payload: &payload,
                    end_stream,
                })?,
            }
            return Ok(true);
        }
        while let Some((header, range)) = self.read.take_frame()? {
            let event = self.dispatch_frame(header, range)?;
            self.flush(deadline)?;
            if let Some(event) = event {
                on_event(event.map_payload(|range| self.read.slice(range)))?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_more(&mut self, deadline: Deadline, eof_message: &str) -> Result<(), H2Error> {
        self.remaining(deadline)?;
        match self.try_fill_read_buf()? {
            ReadProgress::Data => Ok(()),
            ReadProgress::Eof => Err(H2Error::Closed(eof_message.to_owned())),
            ReadProgress::WouldBlock => self.stream.wait(Interest::Read, deadline),
        }
    }

    fn wait_for_send_window(
        &mut self,
        stream_id: u32,
        deadline: Deadline,
    ) -> Result<bool, H2Error> {
        loop {
            while let Some((header, range)) = self.read.take_frame()? {
                let event = self.dispatch_frame(header, range)?;
                self.flush(deadline)?;
                if let Some(event) = event {
                    let aborted = matches!(
                        &event,
                        StreamEvent::Headers {
                            stream_id: sid,
                            end_stream: true,
                            ..
                        } if *sid == stream_id
                    );
                    let owned = event.map_payload(|range| self.read.slice(range).to_vec());
                    self.pending_events.push_back(owned);
                    if aborted {
                        return Ok(true);
                    }
                }
                if self.peer_conn_window > 0 && self.peer_stream_window > 0 {
                    return Ok(false);
                }
            }
            if self.peer_conn_window > 0 && self.peer_stream_window > 0 {
                return Ok(false);
            }
            self.read_more(
                deadline,
                "peer closed HTTP/2 connection while waiting for WINDOW_UPDATE",
            )?;
        }
    }
}
