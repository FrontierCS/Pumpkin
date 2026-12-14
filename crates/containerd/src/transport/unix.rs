use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use prost::Message;
use stdx::Deadline;

use super::{
    GrpcError, GrpcStreamState, H2Conn, H2Error, MAX_DECODING_BYTES, Session, encode_grpc_message,
};
use crate::h2::ReadProgress;
use crate::h2::unix::SendProgress;
use crate::hpack;
use crate::rpc::{self, Call};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

impl<'a> Session<'a, UnixStream> {
    fn dial(socket: &Path, namespace: &'a str, deadline: Deadline) -> Result<Self, String> {
        let by = deadline.earlier(Deadline::after(CONNECT_TIMEOUT));
        let open = || {
            let stream = UnixStream::connect(socket).map_err(H2Error::Io)?;
            stream.set_nonblocking(true).map_err(H2Error::Io)?;
            Self::open(stream, namespace, by)
        };
        open().map_err(|error| {
            format!(
                "connecting to containerd at {} failed: {error}",
                socket.display()
            )
        })
    }

    pub(crate) fn connect(
        socket: &Path,
        namespace: &'a str,
        deadline: Deadline,
    ) -> Result<Self, GrpcError> {
        Self::dial(socket, namespace, deadline).map_err(GrpcError::Transport)
    }

    pub(crate) fn connect_initial(
        socket: &Path,
        namespace: &'a str,
        deadline: Deadline,
    ) -> Result<Self, String> {
        Self::dial(socket, namespace, deadline).map_err(|error| {
            format!(
                "{error}: check that containerd is running and that this user can access its socket"
            )
        })
    }

    pub(crate) fn unary<Req, Resp>(
        &mut self,
        path: &'static str,
        payload: &Req,
        deadline: Deadline,
    ) -> Result<Resp, GrpcError>
    where
        Req: Message,
        Resp: Message + Default,
    {
        rpc::decode(self.send(Call::new(path, payload), deadline), path)
    }

    pub(crate) fn server_streaming<Req, Resp>(
        &mut self,
        path: &'static str,
        payload: &Req,
        deadline: Deadline,
        max_bytes: usize,
    ) -> Result<Vec<Resp>, GrpcError>
    where
        Req: Message,
        Resp: Message + Default,
    {
        let call = Call::new(path, payload).streaming(max_bytes);
        rpc::chunks(self.send(call, deadline), path)
    }
}

pub(crate) struct StreamPump {
    pub(crate) messages: Vec<Vec<u8>>,
    pub(crate) ended: Option<Result<(), GrpcError>>,
}

/// Active gRPC stream owning a dedicated [`H2Conn`] for bidirectional or `poll(2)`-multiplexed I/O.
pub(crate) struct GrpcStream {
    conn: H2Conn<UnixStream>,
    stream_id: u32,
    state: GrpcStreamState,
    queued_messages: VecDeque<Vec<u8>>,
}

impl AsFd for GrpcStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.conn.as_fd()
    }
}

impl GrpcStream {
    fn new(conn: H2Conn<UnixStream>, stream_id: u32) -> Self {
        Self {
            conn,
            stream_id,
            state: GrpcStreamState::new(MAX_DECODING_BYTES),
            queued_messages: VecDeque::new(),
        }
    }

    pub(crate) fn open_bidi(
        socket: &Path,
        namespace: &str,
        path: &str,
        deadline: Deadline,
    ) -> Result<Self, GrpcError> {
        let mut conn = Session::connect(socket, namespace, deadline)?.conn;
        let remaining = conn.remaining(deadline)?;
        let header_block = hpack::encode_request_headers(path, namespace, None, remaining);
        let stream_id = conn.open_stream(&header_block, deadline)?;
        Ok(Self::new(conn, stream_id))
    }

    pub(crate) fn start_unary<Req: Message>(
        socket: &Path,
        namespace: &str,
        path: &str,
        payload: &Req,
        deadline: Deadline,
    ) -> Result<Self, GrpcError> {
        let mut conn = Session::connect(socket, namespace, deadline)?.conn;
        let stream_id = send_unary_request(&mut conn, path, namespace, payload, deadline)?;
        Ok(Self::new(conn, stream_id))
    }

    pub(crate) fn has_buffered_data(&self) -> bool {
        self.state.ended || !self.queued_messages.is_empty() || self.conn.has_buffered_data()
    }

    pub(crate) fn send_message<M: Message>(
        &mut self,
        message: &M,
        deadline: Deadline,
    ) -> Result<(), GrpcError> {
        let framed = encode_grpc_message(message)?;
        self.conn
            .send_data(self.stream_id, &framed, false, deadline)?;
        Ok(())
    }

    pub(crate) fn read_message<M: Message + Default>(
        &mut self,
        deadline: Deadline,
    ) -> Result<Option<M>, GrpcError> {
        loop {
            if let Some(raw) = self.queued_messages.pop_front() {
                let decoded = M::decode(raw.as_slice()).map_err(|err| {
                    GrpcError::Transport(format!("decoding protobuf message failed: {err}"))
                })?;
                return Ok(Some(decoded));
            }
            if self.state.ended {
                self.state.finish_status()?;
                return Ok(None);
            }
            let stream_id = self.stream_id;
            let state = &mut self.state;
            let queued = &mut self.queued_messages;
            self.conn.next_event_with(deadline, |event| {
                state.feed_event_with(stream_id, event, |raw| {
                    queued.push_back(raw.to_vec());
                    Ok(())
                })
            })?;
        }
    }

    pub(crate) fn drain_buffered(&mut self, deadline: Deadline) -> Result<StreamPump, GrpcError> {
        let mut messages: Vec<Vec<u8>> = self.queued_messages.drain(..).collect();
        let stream_id = self.stream_id;
        let state = &mut self.state;
        while !state.ended {
            let got = self.conn.poll_buffered_event_with(deadline, |event| {
                state.feed_event_with(stream_id, event, |raw| {
                    messages.push(raw.to_vec());
                    Ok(())
                })
            })?;
            if !got {
                break;
            }
        }
        let ended = self.state.ended.then(|| self.state.finish_status());
        Ok(StreamPump { messages, ended })
    }

    pub(crate) fn pump_readable(&mut self, deadline: Deadline) -> Result<StreamPump, GrpcError> {
        self.conn.remaining(deadline)?;
        let progress = self.conn.try_fill_read_buf()?;
        let pump = self.drain_buffered(deadline)?;
        if progress == ReadProgress::Eof && pump.ended.is_none() {
            return Err(GrpcError::Transport(
                "peer closed gRPC stream before END_STREAM".to_owned(),
            ));
        }
        Ok(pump)
    }
}

fn send_unary_request<Req: Message>(
    conn: &mut H2Conn<UnixStream>,
    path: &str,
    namespace: &str,
    payload: &Req,
    deadline: Deadline,
) -> Result<u32, GrpcError> {
    let remaining = conn.remaining(deadline)?;
    let header_block = hpack::encode_request_headers(path, namespace, None, remaining);
    let framed = encode_grpc_message(payload)?;
    let stream_id = conn.open_stream(&header_block, deadline)?;
    if let SendProgress::PeerEnded = conn.send_data(stream_id, &framed, true, deadline)? {
        // The queued trailers can explain why the peer refused the rest of the request.
        read_response(conn, stream_id, deadline, MAX_DECODING_BYTES, |_| Ok(()))?;
        return Err(GrpcError::Transport(format!(
            "peer ended gRPC call `{path}` before receiving the complete request"
        )));
    }
    Ok(stream_id)
}

fn read_response(
    conn: &mut H2Conn<UnixStream>,
    stream_id: u32,
    deadline: Deadline,
    limit: usize,
    mut on_message: impl FnMut(&[u8]) -> Result<(), GrpcError>,
) -> Result<(), GrpcError> {
    let mut state = GrpcStreamState::new(limit);
    while !state.ended {
        conn.next_event_with(deadline, |event| {
            state.feed_event_with(stream_id, event, &mut on_message)
        })?;
    }
    conn.finish_stream(stream_id);
    state.finish_status()
}
