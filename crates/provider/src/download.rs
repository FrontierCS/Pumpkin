//! Download one asset under a common deadline, checking every file before publication.

use std::fs::File;
use std::io::{self, Write};
use std::time::Duration;

use http_client::http::uri::Scheme;
use http_client::http::{Request, StatusCode, Uri, header};
use http_client::live::{Body, send};
use http_client::redirect;
use schema::ir::{AssetFile, Sha256Digest};
use sha2::{Digest as _, Sha256};
use stdx::Deadline;

const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// Bounds a trickling server while admitting ~70 GiB at 10 MiB/s.
const FETCH_TIMEOUT: Duration = Duration::from_hours(2);

const MAX_REDIRECTS: u32 = 40;

pub struct Download<'a> {
    tls: &'a tls::Client,
    by: Deadline,
    interrupted: &'a dyn Fn() -> bool,
}

impl<'a> Download<'a> {
    pub fn new(tls: &'a tls::Client, interrupted: &'a dyn Fn() -> bool) -> Self {
        Self {
            tls,
            interrupted,
            by: Deadline::after(FETCH_TIMEOUT),
        }
    }

    fn get(&self, url: &str) -> io::Result<Body> {
        let mut uri: Uri = url.parse().map_err(io::Error::other)?;
        for _ in 0..=MAX_REDIRECTS {
            if uri.scheme() != Some(&Scheme::HTTPS) {
                return Err(io::Error::other("asset downloads require HTTPS"));
            }
            let left = self.by.remaining().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("the fetch took over {FETCH_TIMEOUT:?}"),
                )
            })?;
            let request = Request::get(uri.clone())
                .body(Vec::new())
                .map_err(io::Error::other)?;
            let response = send(request, self.tls, left, STALL_TIMEOUT)?;
            match response.status() {
                status if status.is_success() => return Ok(response.into_body()),
                StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT => {
                    let location = response
                        .headers()
                        .get(header::LOCATION)
                        .and_then(|header| header.to_str().ok())
                        .ok_or_else(|| io::Error::other("asset redirect lacks a valid Location"))?;
                    uri = redirect(&uri, location)?;
                }
                status => return Err(io::Error::other(format!("HTTP {status}"))),
            }
        }
        Err(io::Error::other(format!(
            "exceeded {MAX_REDIRECTS} asset redirects"
        )))
    }

    pub fn fetch(&self, file: &AssetFile, written: &mut File) -> Result<(), String> {
        if (self.interrupted)() {
            return Err("asset download interrupted".into());
        }
        let AssetFile {
            path,
            url,
            size,
            sha256,
        } = file;
        let failed =
            |error: &dyn std::fmt::Display| format!("fetching `{path}` from {url} failed: {error}");
        let body = self.get(url.as_str()).map_err(|error| failed(&error))?;
        let mut hashed = Hashed {
            to: written,
            interrupted: self.interrupted,
            sha256: Sha256::new(),
        };
        // Read one extra byte to detect oversized responses.
        let fetched = body
            .copy_to(&mut hashed, size.saturating_add(1))
            .map_err(|error| failed(&error))?;
        if fetched != *size {
            let held = if fetched > *size {
                format!("holds more than its {size} bytes")
            } else {
                format!("ends after {fetched} of its {size} bytes")
            };
            return Err(format!(
                "`{path}` from {url} {held}: give the size of the file that the URL serves"
            ));
        }
        let found = Sha256Digest::from(<[u8; 32]>::from(hashed.sha256.finalize()));
        if found != *sha256 {
            return Err(format!(
                "`{path}` from {url} has the SHA-256 {found}, not the pinned {sha256}: give the \
                 SHA-256 of the file that the URL serves"
            ));
        }
        Ok(())
    }
}

struct Hashed<'f> {
    to: &'f mut File,
    sha256: Sha256,
    interrupted: &'f dyn Fn() -> bool,
}

impl Write for Hashed<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if (self.interrupted)() {
            return Err(io::Error::other("asset download interrupted"));
        }
        let written = self.to.write(bytes)?;
        self.sha256.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}
