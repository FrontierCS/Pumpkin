use prost::Message;

use crate::transport::{GrpcError, encode_grpc_message};

pub(crate) struct Call {
    pub path: &'static str,
    pub framed: Result<Vec<u8>, GrpcError>,
    pub lease: Option<String>,
    pub stream_limit: Option<usize>,
}

impl Call {
    pub(crate) fn new(path: &'static str, message: &impl Message) -> Self {
        Self {
            path,
            framed: encode_grpc_message(message),
            lease: None,
            stream_limit: None,
        }
    }

    pub(crate) fn streaming(mut self, limit: usize) -> Self {
        self.stream_limit = Some(limit.min(crate::transport::MAX_DECODING_BYTES));
        self
    }

    pub(crate) fn leased(mut self, lease: &str) -> Self {
        self.lease = Some(lease.to_owned());
        self
    }
}

pub(crate) type Reply = Result<Vec<Vec<u8>>, Failure>;

#[derive(Debug)]
pub(crate) struct Failure {
    pub error: GrpcError,
    pub unsent: bool,
}

pub(crate) fn decode<T: Message + Default>(
    reply: Reply,
    path: &'static str,
) -> Result<T, GrpcError> {
    let messages = reply.map_err(|failure| failure.error)?;
    let [bytes] = messages.as_slice() else {
        return Err(GrpcError::Transport(format!(
            "unary gRPC call `{path}` returned {} messages (expected 1)",
            messages.len()
        )));
    };
    T::decode(bytes.as_slice()).map_err(|error| {
        GrpcError::Transport(format!(
            "decoding unary response for `{path}` failed: {error}"
        ))
    })
}

pub(crate) fn chunks<T: Message + Default>(
    reply: Reply,
    path: &'static str,
) -> Result<Vec<T>, GrpcError> {
    reply
        .map_err(|failure| failure.error)?
        .into_iter()
        .map(|bytes| {
            T::decode(bytes.as_slice()).map_err(|err| {
                GrpcError::Transport(format!(
                    "decoding streamed response for `{path}` failed: {err}"
                ))
            })
        })
        .collect()
}
