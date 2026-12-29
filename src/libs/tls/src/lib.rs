//! TLS for the connections that a readiness loop drives ([`streams`]).

use std::io;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};

pub mod streams;
mod transport;
use transport::Transport;

/// A TLS client, and the roots it trusts, which its clones share.
#[derive(Clone, Debug)]
pub struct Client {
    config: Arc<ClientConfig>,
}

impl Client {
    /// A client for the Web, with public roots and rustls's default TLS versions.
    pub fn web_pki() -> Self {
        Self::web(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
    }

    /// Trust only the usable DER certificates in a root bundle with rustls's
    /// default TLS versions. Reject a bundle with no usable roots.
    pub fn trusting_der(roots: impl IntoIterator<Item = Vec<u8>>) -> io::Result<Self> {
        let mut store = RootCertStore::empty();
        store.add_parsable_certificates(roots.into_iter().map(CertificateDer::from));
        if store.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the certificate bundle contains no usable TLS roots",
            ));
        }
        Ok(Self::web(store))
    }

    fn web(roots: RootCertStore) -> Self {
        // `ring`, the one backend that the workspace builds `rustls` with.
        let provider = rustls::crypto::ring::default_provider();
        let Ok(builder) = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
        else {
            unreachable!("ring supports rustls's default TLS versions")
        };
        let config = builder.with_root_certificates(roots).with_no_client_auth();
        Self {
            config: Arc::new(config),
        }
    }

    fn connection(&self, server: ServerName<'static>) -> io::Result<ClientConnection> {
        ClientConnection::new(Arc::clone(&self.config), server).map_err(|error| tls(&error))
    }
}

fn tls(error: &rustls::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("TLS failed: {error}"))
}
