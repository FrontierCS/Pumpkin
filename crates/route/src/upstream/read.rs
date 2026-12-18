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
        Self(const { NonZeroU32::new(300).unwrap() })
    }
}

impl ReadIdle {
    pub(super) fn duration(self) -> Duration {
        Duration::from_secs(self.0.get().into())
    }
}

pub(super) fn agent(config: ureq::config::Config) -> ureq::Agent {
    // Observe the TCP wait only. Reading one HTTP chunk can require many TLS records.
    let connector = TcpConnector::default()
        .chain(SocketReads)
        .chain(RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

#[derive(Debug, Clone, Copy)]
pub struct ReadWait {
    until: Duration,
    reason: ureq::Timeout,
}

impl ReadWait {
    pub(super) fn new(now: Duration, timeout: NextTimeout) -> Self {
        let timeout = timeout.for_read();
        Self {
            until: now.saturating_add(*timeout.after),
            reason: timeout.reason,
        }
    }

    /// Reject a late wake even if the OS returned data.
    pub fn check(self, now: Duration) -> io::Result<()> {
        if now >= self.until {
            Err(ureq::Error::Timeout(self.reason).into_io())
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

impl Cut {
    pub(super) fn preempted(now: Duration, by: Duration, cancelled: bool) -> Option<Self> {
        if cancelled {
            Some(Self::Cancelled)
        } else {
            (now >= by).then_some(Self::Deadline)
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "exempt until its rewrite from a lint stricter than Google's guide, as \
                  xtask/tests/it/tidy_repository/exempt.rs lists"
    )]
    pub(super) fn read(error: &ureq::Error, idle: ReadIdle) -> Self {
        match error {
            ureq::Error::Timeout(ureq::Timeout::PerRead) => Self::IdleRead { seconds: idle.0 },
            ureq::Error::Timeout(ureq::Timeout::Global) => Self::Deadline,
            _ => Self::Upstream,
        }
    }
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
struct SocketReads;

#[derive(Debug)]
struct Bounded<T> {
    inner: T,
}

impl<T: Transport> Connector<T> for SocketReads {
    type Out = Bounded<T>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<T>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| Bounded { inner }))
    }
}

impl<T: Transport> Transport for Bounded<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let read = ReadWait::new(Duration::ZERO, timeout);
        let start = Instant::now();
        let result = self.inner.await_input(timeout);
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
