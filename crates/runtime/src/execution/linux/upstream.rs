use std::io::{self, ErrorKind};
use std::time::Duration;

use carrier::socket::Poll;
use tls::Client;
use tls::streams::{Destination, Dns, Streams};

use super::{Endpoint, Ready};

pub(super) struct Upstreams<'a> {
    pub(super) streams: Streams<'a>,
    client: Option<Client>,
}

impl<'a> Upstreams<'a> {
    pub(super) fn new(enabled: bool, dns: Dns<'a>) -> Self {
        Self {
            streams: Streams::new(Poll::EXTERNAL.start..super::tunnel::TOKENS.start, dns),
            client: enabled.then(Client::web_pki),
        }
    }

    pub(super) fn open(
        &mut self,
        poll: &mut Poll,
        id: u64,
        endpoint: &Endpoint,
        now: Duration,
        by: Duration,
    ) -> io::Result<()> {
        let client = self.client.as_ref().ok_or(ErrorKind::Unsupported)?;
        let destination = Destination {
            host: &endpoint.host,
            port: endpoint.port,
            client: endpoint.secure.then_some(client),
        };
        self.streams.open(poll, id, destination, now, by)
    }

    pub(super) fn advance(
        &mut self,
        poll: &mut Poll,
        now: Duration,
        events: &mut Vec<u64>,
        ready: &mut Vec<Ready>,
    ) -> io::Result<()> {
        let completed = self.streams.advance(poll, now, events)?;
        ready.extend(
            completed
                .into_iter()
                .map(|(id, result)| Ready::Upstream(id, result)),
        );
        Ok(())
    }
}
