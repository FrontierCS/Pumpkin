//! A connection to a guest port through rayrun's attach endpoint: an HTTP Upgrade whose body is
//! the raw stream, which the gateway speaks a sandbox's session over.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::time::Duration;

use provider::SandboxId;
use stdx::Deadline;

use crate::Settings;

/// The most bytes of an attach response's headers, which an Upgrade's are far under.
const MAX_HEADERS: usize = 8 << 10;

/// How long connecting to the API may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A stream to a sandbox's guest port, over the API's TLS or, for a development API, plain.
pub(crate) enum Remote {
    Plain(TcpStream),
    Tls(tls::Stream),
}

impl Remote {
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Plain(stream) => stream.try_clone().map(Self::Plain),
            Self::Tls(stream) => stream.try_clone().map(Self::Tls),
        }
    }

    pub(crate) fn shutdown(&self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.shutdown(Shutdown::Both),
            Self::Tls(stream) => stream.shutdown(),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.set_read_timeout(timeout),
            Self::Tls(stream) => stream.set_read_timeout(timeout),
        }
    }
}

impl Read for Remote {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Remote {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Opens a stream to guest port `port` of sandbox `id`, through the attach endpoint of the API at
/// `settings`' URL, by `deadline`.
pub(crate) fn open(
    settings: &Settings,
    id: &SandboxId,
    port: u16,
    deadline: Deadline,
) -> Result<Remote, String> {
    let (scheme, authority, base) = parts(settings.url.as_str())?;
    let (host, api_port) = authority.split_once(':').map_or_else(
        || (authority, default_port(scheme)),
        |(host, port)| {
            let port = port.parse::<u16>().unwrap_or(default_port(scheme));
            (host, port)
        },
    );
    let stream = connect(&format!("{host}:{api_port}"), deadline)?;
    let mut remote = match scheme {
        "https" => {
            let client = tls_client(settings)?;
            let stream = client
                .connect(stream, host, deadline)
                .map_err(|error| format!("attaching to `{host}` over TLS failed: {error}"))?;
            Remote::Tls(stream)
        }
        "http" => Remote::Plain(stream),
        other => {
            return Err(format!(
                "`{other}` is no API scheme: give `https` or `http`"
            ));
        }
    };
    let token = settings.token()?;
    let path = path(base, id, port);
    let host_header = if api_port == default_port(scheme) {
        host.to_owned()
    } else {
        format!("{host}:{api_port}")
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {token}\r\n\
         Connection: Upgrade\r\nUpgrade: rayrun-attach/1\r\n\r\n"
    );
    remote
        .write_all(request.as_bytes())
        .and_then(|()| remote.flush())
        .map_err(|error| format!("the attach request can't be sent: {error}"))?;
    let status = read_status(&mut remote, deadline)?;
    if status != 101 {
        return Err(format!(
            "rayrun refused the attach of sandbox `{}`'s port {port} with {status}",
            id.as_str()
        ));
    }
    Ok(remote)
}

/// The scheme, authority, and base path of `url`, such as `https`, `api.rayrunos.com`, and `v1`.
fn parts(url: &str) -> Result<(&str, &str, &str), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("`{url}` isn't a rayrun API's URL: give one with a scheme"))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err(format!(
            "`{url}` names no host: give one such as `api.rayrunos.com`"
        ));
    }
    Ok((scheme, authority, path))
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 80 }
}

fn connect(address: &str, deadline: Deadline) -> Result<TcpStream, String> {
    let addresses = address
        .to_socket_addrs()
        .map_err(|error| format!("`{address}` names no address: {error}"))?;
    let mut failed = None;
    for address in addresses {
        let Some(left) = deadline.remaining() else {
            break;
        };
        match TcpStream::connect_timeout(&address, left.min(CONNECT_TIMEOUT)) {
            Ok(stream) => match stdx::net::set_options(&stream) {
                Ok(()) => return Ok(stream),
                Err(error) => failed = Some(error),
            },
            Err(error) => failed = Some(error),
        }
    }
    Err(match failed {
        Some(error) => format!("the API at `{address}` can't be reached: {error}"),
        None => format!("the API at `{address}` can't be reached by the deadline"),
    })
}

/// The TLS client that trusts `settings`' CA, or Web PKI's roots.
pub(crate) fn tls_client(settings: &Settings) -> Result<tls::Client, String> {
    match settings.ca()? {
        Some(ca) => tls::Client::trusting(&ca)
            .map_err(|error| format!("the rayrun CA can't be trusted: {error}")),
        None => Ok(tls::Client::trusting_roots(webpki_roots::TLS_SERVER_ROOTS)),
    }
}

fn path(base: &str, id: &SandboxId, port: u16) -> String {
    let base = base.trim_matches('/');
    if base.is_empty() {
        format!("/sandboxes/{}/attach/{port}", id.as_str())
    } else {
        format!("/{base}/sandboxes/{}/attach/{port}", id.as_str())
    }
}

/// Reads the response's status line and headers, one byte at a time, so that no byte of the
/// session that follows them is consumed. Each read waits no later than `deadline`; the session
/// that follows reads without that bound.
fn read_status(remote: &mut Remote, deadline: Deadline) -> Result<u16, String> {
    let mut head = Vec::new();
    loop {
        let Some(left) = deadline.remaining() else {
            return Err("the attach's answer didn't come by the deadline".to_owned());
        };
        let wait = (left != Duration::MAX).then_some(left);
        remote
            .set_read_timeout(wait)
            .map_err(|error| format!("the attach's answer can't be read: {error}"))?;
        let mut byte = [0; 1];
        match remote.read_exact(&mut byte) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err("the attach's answer didn't come by the deadline".to_owned());
            }
            Err(error) => return Err(format!("the attach's answer can't be read: {error}")),
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() >= MAX_HEADERS {
            return Err(format!(
                "the attach's answer holds more than {MAX_HEADERS} bytes of headers: expected an \
                 HTTP Upgrade"
            ));
        }
    }
    remote
        .set_read_timeout(None)
        .map_err(|error| format!("the attach's session can't be read: {error}"))?;
    let head = String::from_utf8_lossy(&head);
    let Some(line) = head.lines().next() else {
        return Err(
            "the attach's answer holds no status line: expected an HTTP Upgrade".to_owned(),
        );
    };
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            format!("the attach's answer begins `{line}`, which names no status: expected an HTTP Upgrade")
        })?;
    Ok(status)
}
#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::TcpListener;
    use std::path::Path;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use super::*;

    #[test]
    fn attaches_over_an_upgrade() {
        let dir = test_support::TestDir::new();
        let token = dir.path().join("token");
        fs::write(&token, "tok").unwrap();
        let (port, server) = serve("/v1/sandboxes/sb-1/attach/7434");
        let settings = settings_at(port, &token);
        let id = SandboxId::from("sb-1".to_owned());
        let mut remote = open(
            &settings,
            &id,
            7434,
            Deadline::after(Duration::from_secs(5)),
        )
        .unwrap();
        remote.write_all(b"ping").unwrap();
        let mut echoed = [0; 4];
        remote.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"ping");
        server.join().unwrap();
    }

    #[test]
    fn refuses_an_answer_that_is_not_an_upgrade() {
        let dir = test_support::TestDir::new();
        let token = dir.path().join("token");
        fs::write(&token, "tok").unwrap();
        let (port, server) = serve_reply(b"HTTP/1.1 403 Forbidden\r\n\r\n");
        let settings = settings_at(port, &token);
        let id = SandboxId::from("sb-1".to_owned());
        let Err(error) = open(
            &settings,
            &id,
            7434,
            Deadline::after(Duration::from_secs(5)),
        ) else {
            panic!("the attach was accepted");
        };
        assert!(error.contains("403"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn a_stalled_answer_ends_by_the_deadline() {
        let dir = test_support::TestDir::new();
        let token = dir.path().join("token");
        fs::write(&token, "tok").unwrap();
        let (port, server) = serve_reply(b"");
        let settings = settings_at(port, &token);
        let id = SandboxId::from("sb-1".to_owned());
        let started = Instant::now();
        let Err(error) = open(
            &settings,
            &id,
            7434,
            Deadline::after(Duration::from_millis(100)),
        ) else {
            panic!("the attach was accepted");
        };
        assert!(error.contains("didn't come by the deadline"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "waited {:?}",
            started.elapsed()
        );
        server.join().unwrap();
    }

    fn settings_at(port: u16, token: &Path) -> Settings {
        let text = format!(
            r#"
url = "http://127.0.0.1:{port}/v1"
token_file = "{}"
image_prefix = "pumpkin"
classes.cpu2 = {{ cpu_cores = 2, memory_mb = 4096 }}
"#,
            token.display()
        );
        toml::from_str(&text).unwrap()
    }

    fn serve_reply(reply: &'static [u8]) -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            loop {
                let mut byte = [0; 1];
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            stream.write_all(reply).unwrap();
            stream.flush().unwrap();
            if reply.is_empty() {
                thread::sleep(Duration::from_millis(500));
            }
        });
        (port, server)
    }

    fn serve(path: &str) -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let path = path.to_owned();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            loop {
                let mut byte = [0; 1];
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&head);
            assert_eq!(head.lines().next().unwrap(), format!("GET {path} HTTP/1.1"));
            stream
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: rayrun-attach/1\r\n\
                      Connection: Upgrade\r\n\r\n",
                )
                .unwrap();
            let mut echoed = [0; 4];
            stream.read_exact(&mut echoed).unwrap();
            stream.write_all(&echoed).unwrap();
            stream.flush().unwrap();
        });
        (port, server)
    }
}
