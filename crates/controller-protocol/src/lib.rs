//! What both ends of the link between a client and its controller agree on: the link's requests
//! and answers ([`link`]), and the manifests of the trees and builds that the client sends
//! ([`manifest`]).

pub mod link;
pub mod manifest;
