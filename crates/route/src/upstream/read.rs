use std::num::NonZeroU32;
use std::time::{Duration, Instant};
use std::{fmt, io};

use serde::{Deserialize, Serialize};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, NextTimeout, RustlsConnector, TcpConnector, Transport,
};

/// The longest a single upstream read may wait, in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ReadIdle(pub NonZeroU32);

impl Default for ReadIdle {
    fn default() -> Self {
        Self(NonZeroU32::new(300).unwrap_or(NonZeroU32::MIN))
    }
}

impl ReadIdle {
    /// When the next transport read must wake, on the clock that supplied both times.
    pub fn waiting(self, now: Duration, deadline: Duration) -> ReadWait {
        self.read_budget(
            now,
            NextTimeout {
                after: deadline.saturating_sub(now).into(),
                ..NextTimeout::default()
            },
        )
    }

    fn read_budget(self, now: Duration, mut timeout: NextTimeout) -> ReadWait {
        timeout.per_read = Some(Duration::from_secs(u64::from(self.0.get())).into());
        let timeout = timeout.for_read();
        ReadWait {
            until: now.saturating_add(*timeout.after),
            timeout,
        }
    }

    pub(super) fn agent(self, config: ureq::config::Config) -> ureq::Agent {
        // Apply the read budget at TCP. TLS may need to read while writing a request.
        let connector = TcpConnector::default()
            .chain(SocketReads(self))
            .chain(RustlsConnector::default());
        ureq::Agent::with_parts(config, connector, DefaultResolver::default())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReadWait {
    pub until: Duration,
    timeout: NextTimeout,
}

impl ReadWait {
    /// Rejects bytes observed after this read expired, including a late OS wake.
    pub fn check(self, now: Duration) -> io::Result<()> {
        if now >= self.until {
            Err(ureq::Error::Timeout(self.timeout.reason).into_io())
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cut {
    IdleRead { seconds: NonZeroU32 },
    Deadline,
    Cancelled,
    Upstream,
    Downstream,
}

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdleRead { seconds } => write!(f, "the upstream read was idle for {seconds} s"),
            Self::Deadline => f.write_str("the request deadline passed"),
            Self::Cancelled => f.write_str("the route ended"),
            Self::Upstream => f.write_str("the upstream response broke off"),
            Self::Downstream => f.write_str("the response could not reach the sandbox"),
        }
    }
}

#[derive(Debug)]
struct SocketReads(ReadIdle);

#[derive(Debug)]
struct Bounded<T> {
    inner: T,
    read_idle: ReadIdle,
}

impl<T: Transport> Connector<T> for SocketReads {
    type Out = Bounded<T>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<T>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| Bounded {
            inner,
            read_idle: self.0,
        }))
    }
}

impl<T: Transport> Transport for Bounded<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let read = self.read_idle.read_budget(Duration::ZERO, timeout);
        let start = Instant::now();
        let result = self.inner.await_input(read.timeout);
        // The OS can wake after the selected deadline with bytes ready.
        read.check(start.elapsed()).map_err(ureq::Error::from)?;
        result
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.inner.transmit_output(amount, timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }
}
