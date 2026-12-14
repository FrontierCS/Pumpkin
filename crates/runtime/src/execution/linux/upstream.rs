use std::io::{self, ErrorKind};
use std::time::Duration;

use carrier::socket::Poll;
use tls::Client;
use tls::streams::{Destination, Dns, Streams};

use super::{Endpoint, Ready};

pub(super) struct Upstreams {
    pub(super) streams: Streams,
    client: Option<Client>,
}

impl Upstreams {
    pub(super) fn new(workflow: &schema::workflow::Workflow, dns: Dns) -> io::Result<Self> {
        let enabled = workflow
            .roles()
            .any(|(role, _)| workflow.model(role).is_some());
        let client = if enabled {
            dns.system()?;
            Some(Client::web_pki())
        } else {
            None
        };
        Ok(Self {
            streams: Streams::new(Poll::EXTERNAL.start..super::tunnel::TOKENS.start, dns),
            client,
        })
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
