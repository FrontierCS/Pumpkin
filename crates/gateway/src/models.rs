use std::collections::BTreeMap;

use schema::sandbox::{MAX_MODEL_REQUEST_BYTES, MAX_MODEL_REQUESTS_IN_FLIGHT};

use super::{ModelRequest, broke};

pub(super) struct Models {
    enabled: bool,
    pub(super) flight: BTreeMap<u32, Exchange>,
}

pub(super) enum Exchange {
    Receiving { request: ModelRequest, due: usize },
    Ready,
    Streaming,
    Ending,
}

impl Models {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            flight: BTreeMap::new(),
        }
    }

    pub(super) fn open(
        &mut self,
        number: u32,
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        size: u64,
    ) -> Result<Option<ModelRequest>, String> {
        if !self.enabled {
            return Err(broke(&format!(
                "it opened model request {number}, but the session takes no model requests: send \
                 one only on a session accepted to take them"
            )));
        }
        if size > MAX_MODEL_REQUEST_BYTES {
            return Err(broke(&format!(
                "it opened model request {number} with a body of {size} bytes, more than the \
                 protocol's {MAX_MODEL_REQUEST_BYTES}"
            )));
        }
        // `ModelRequest`'s readers rely on lowercase names, as the protocol has them. The message
        // leaves the name unquoted, as it may be anything the sandbox chose.
        if headers
            .iter()
            .any(|(name, _)| name.bytes().any(|b| b.is_ascii_uppercase()))
        {
            return Err(broke(&format!(
                "it opened model request {number} with a header name that is not in lowercase"
            )));
        }
        if self.flight.contains_key(&number) {
            return Err(broke(&format!(
                "it opened model request {number}, which is in flight"
            )));
        }
        if self.flight.len() >= MAX_MODEL_REQUESTS_IN_FLIGHT {
            return Err(broke(&format!(
                "it opened model request {number} while {MAX_MODEL_REQUESTS_IN_FLIGHT} are in \
                 flight, the most the protocol allows"
            )));
        }
        let size = usize::try_from(size).map_err(|_| broke("the model request is too large"))?;
        let request = ModelRequest {
            method,
            path,
            headers,
            body: Vec::new(),
        };
        if size == 0 {
            self.flight.insert(number, Exchange::Ready);
            Ok(Some(request))
        } else {
            self.flight
                .insert(number, Exchange::Receiving { request, due: size });
            Ok(None)
        }
    }

    pub(super) fn data(
        &mut self,
        number: u32,
        bytes: Vec<u8>,
    ) -> Result<Option<ModelRequest>, String> {
        let Some(Exchange::Receiving { request, due }) = self.flight.get_mut(&number) else {
            return Err(broke(&format!(
                "it sent data for model request {number}, which is not open"
            )));
        };
        let len = bytes.len();
        let Some(left) = due.checked_sub(len) else {
            return Err(broke(&format!(
                "it sent {len} bytes of model request {number}'s body, past its size: {due} were \
                 left"
            )));
        };
        if request.body.is_empty() {
            request.body = bytes;
        } else {
            // A short final frame need not double the allocation for a large upload.
            if left == 0 {
                request.body.reserve_exact(len);
            }
            request.body.extend_from_slice(&bytes);
        }
        *due = left;
        if left != 0 {
            return Ok(None);
        }
        let Some(Exchange::Receiving { request, .. }) = self.flight.insert(number, Exchange::Ready)
        else {
            unreachable!("only an open request receives its last frame")
        };
        Ok(Some(request))
    }
}
