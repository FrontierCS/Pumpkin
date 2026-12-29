//! A TLS server for tests.
//!
//! Its keys are made for these tests, and are public, so they keep nothing secret.

use std::io::{self, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::HUNG;

/// The name the stand-in's certificate is for.
pub const NAME: &str = "localhost";

/// The root the stand-in's certificates are issued from, valid until 2126.
const ROOT: &str = "\
-----BEGIN CERTIFICATE-----
MIIBpTCCAUugAwIBAgIUX1qVhwS8EBcyQcSj/kipoocLGNAwCgYIKoZIzj0EAwIw
HzEdMBsGA1UEAwwUUHVtcGtpbiB0ZXN0IGVkZ2UgQ0EwIBcNMjYxMTI1MTcwODE4
WhgPMjEyNjExMDExNzA4MThaMB8xHTAbBgNVBAMMFFB1bXBraW4gdGVzdCBlZGdl
IENBMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEY164RmC4MPXW87raiMlSOVe/
g7HlrBnS3+zj1huexm7yyPzlly12JS+JeDLKZcyRdzSPfFmXsBMruVKJTGQfh6Nj
MGEwHQYDVR0OBBYEFAOBRr6eg0g7mnp242fjeaJ2iR6HMB8GA1UdIwQYMBaAFAOB
Rr6eg0g7mnp242fjeaJ2iR6HMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQD
AgIEMAoGCCqGSM49BAMCA0gAMEUCIHwH1IGe0DLNpA2Umzj4v6DMzCLA8WpMVpWv
is73Kr9FAiEAyKCr5UdL5tniJpnWIuRKxcvQXOCcUJSVhao718kugyU=
-----END CERTIFICATE-----
";

/// The stand-in's certificate, for [`NAME`], issued from its root, in PEM.
const CERTIFICATE: &str = "\
-----BEGIN CERTIFICATE-----
MIIBxDCCAWqgAwIBAgIUfp8aIQV48VBpnvt4LAoUMw0Y88wwCgYIKoZIzj0EAwIw
HzEdMBsGA1UEAwwUUHVtcGtpbiB0ZXN0IGVkZ2UgQ0EwIBcNMjYxMTI1MTcwODE4
WhgPMjEyNjExMDExNzA4MThaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqG
SM49AgEGCCqGSM49AwEHA0IABG8MzAcolZjlUATi6HCd6ciL/Dz8zNnJS0x0Ly27
cvEdEZxlguQ7MEUTrnPrNzg0XhRewh+1c2MyJsA+F/RUPaSjgYwwgYkwFAYDVR0R
BA0wC4IJbG9jYWxob3N0MAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/BAQDAgeAMBMG
A1UdJQQMMAoGCCsGAQUFBwMBMB0GA1UdDgQWBBRyfvbanv0zmTVil4luAtJpLGTR
VjAfBgNVHSMEGDAWgBQDgUa+noNIO5p6duNn43midokehzAKBggqhkjOPQQDAgNI
ADBFAiAwUMXKhIuGFe2wVAcvCswSRSNV+xKFf6wlnw3SdwqZHQIhAMyAuU089J6N
rI7hmyifu8g6rC4SBV2yZIjVr4p2Lpul
-----END CERTIFICATE-----
";

/// The private key of [`CERTIFICATE`], in PEM.
const KEY: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgduDj3lMErdXjX0KQ
q4er0QMUxd6j0ukG1dEhzdZUtW+hRANCAARvDMwHKJWY5VAE4uhwnenIi/w8/MzZ
yUtMdC8tu3LxHRGcZYLkOzBFE65z6zc4NF4UXsIftXNjMibAPhf0VD2k
-----END PRIVATE KEY-----
";

/// A TLS server, which shows one certificate.
pub struct Server(Arc<ServerConfig>);

/// The server's end of a connection.
pub type Secured = StreamOwned<ServerConnection, TcpStream>;

impl Server {
    /// Shows `certificate`, in DER, whose key is `key`, of PKCS #8 in DER.
    ///
    /// # Panics
    ///
    /// Panics if either can't be read.
    pub fn new(certificate: &[u8], key: &[u8]) -> Self {
        let certificate = CertificateDer::from(certificate.to_vec());
        let key = PrivateKeyDer::try_from(key.to_vec()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key);
        Self(Arc::new(config.unwrap()))
    }

    /// Fails if the client refuses the certificate, or is silent for longer than a test may hang.
    pub fn accept(&self, mut stream: TcpStream) -> io::Result<Secured> {
        stream.set_read_timeout(Some(HUNG))?;
        let connection = ServerConnection::new(Arc::clone(&self.0));
        let mut connection = connection.map_err(io::Error::other)?;
        while connection.is_handshaking() {
            connection.complete_io(&mut stream)?;
        }
        Ok(StreamOwned::new(connection, stream))
    }
}

/// A TLS server that shows the stand-in's certificate.
///
/// # Panics
///
/// Panics if the stand-in's certificate or key, constants, can't be read.
pub fn server() -> Server {
    let certificate = CertificateDer::from_pem_slice(CERTIFICATE.as_bytes()).unwrap();
    let key = PrivatePkcs8KeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
    Server::new(&certificate, key.secret_pkcs8_der())
}

/// The root that the stand-in's certificates are issued from, in DER.
///
/// # Panics
///
/// Panics if the stand-in's root, a constant, can't be read.
pub fn root() -> Vec<u8> {
    CertificateDer::from_pem_slice(ROOT.as_bytes())
        .unwrap()
        .to_vec()
}

/// Serves each connection on the loopback, one at a time, as long as the process lasts. Returns the
/// port.
///
/// # Panics
///
/// Panics if it can't listen.
pub fn front_of(mut serve: impl FnMut(&mut Secured) + Send + 'static) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let Ok(mut secured) = server().accept(stream) else {
                continue;
            };
            serve(&mut secured);
            secured.conn.send_close_notify();
            let _ = secured.flush();
        }
    });
    port
}
