//! A simulated service exposes the same operations as a live provider.
//! The peer supplies external replies and time, never driver decisions.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use schema::ir::{CompanionName, Name};
use schema::sandbox::{Attestation, Endpoint, PrivateDial, RegistrationGrant};

use crate::command::{Command, Output, Service};
use crate::operation::Prepare;
use crate::{Admits, Created, ListenDials, Listened, SandboxId};

/// The services of one installation, keyed by the names used for placement.
pub type Providers<'p> = BTreeMap<Name, &'p dyn crate::Simulated>;

pub enum Backend<'a> {
    Local(&'a dyn LocalPeer),
    Private {
        service: &'a dyn Service<PrivateDial, (Created, Admits)>,
        peer: &'a dyn PrivatePeer,
    },
    Tunnel {
        service: &'a dyn Service<ListenDials, Listened>,
        peer: &'a dyn TunnelPeer,
    },
}

pub struct Reply {
    pub delay: Duration,
    pub output: Output,
}

pub trait LocalPeer: Prepare {
    fn running(&self, id: &SandboxId) -> bool;
}

pub trait Peer {
    fn publish_image(&self, image: &schema::ir::Image) -> Result<crate::ImageRef, String>;
    fn sandboxd(&self) -> crate::SandboxdRef;
    fn execute(&self, now: Duration, command: &Command) -> Reply;
}

pub trait PrivatePeer: Peer {
    /// Delay until the sandbox dials the gateway, or no dial after a failed boot.
    fn boot(&self, id: &SandboxId) -> Option<Duration>;
    fn identity(&self, id: &SandboxId) -> Result<(Attestation, IpAddr), String>;
}

pub trait TunnelPeer: Peer {
    fn admit(
        &self,
        id: &SandboxId,
        endpoint: &Endpoint,
        grant: &RegistrationGrant,
    ) -> Result<(), String>;

    fn relay(
        &self,
        _id: &SandboxId,
        _endpoint: &Endpoint,
        _name: &CompanionName,
        _grant: &RegistrationGrant,
        _certificate: &[u8],
    ) -> Result<(), String> {
        Err("the simulated peer does not support companion relays".into())
    }
}
