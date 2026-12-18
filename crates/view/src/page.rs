//! The page that reads the view's data in a browser, its files compiled into `pumpkin`: an
//! `index.html` at `/`, and its modules of script, its style and its font, each at its own path
//! below a directory named by their digest, so that a browser keeps each as long as it likes and
//! a build with other files names other paths. The page carries no data, so no request of it
//! needs the token: the page takes the token from the address that `pumpkin view` printed, and
//! sends it with each request of the data.

use std::fmt::Write as _;

use miniz_oxide::deflate::CompressionLevel;
use schema::ir::Sha256Digest;
use sha2::{Digest as _, Sha256};

use super::http::{self, ContentType, Response};

/// The page's files, by the path each is served at, with its type.
const FILES: [(&str, ContentType, &[u8]); 26] = [
    ("/", ContentType::Html, include_bytes!("page/index.html")),
    (
        "/app.js",
        ContentType::Javascript,
        include_bytes!("page/app.js"),
    ),
    (
        "/diff.js",
        ContentType::Javascript,
        include_bytes!("page/diff.js"),
    ),
    (
        "/failure.js",
        ContentType::Javascript,
        include_bytes!("page/failure.js"),
    ),
    (
        "/h.js",
        ContentType::Javascript,
        include_bytes!("page/h.js"),
    ),
    (
        "/inspector.js",
        ContentType::Javascript,
        include_bytes!("page/inspector.js"),
    ),
    (
        "/key.js",
        ContentType::Javascript,
        include_bytes!("page/key.js"),
    ),
    (
        "/lanes.js",
        ContentType::Javascript,
        include_bytes!("page/lanes.js"),
    ),
    (
        "/ledger.js",
        ContentType::Javascript,
        include_bytes!("page/ledger.js"),
    ),
    (
        "/list.js",
        ContentType::Javascript,
        include_bytes!("page/list.js"),
    ),
    (
        "/log.js",
        ContentType::Javascript,
        include_bytes!("page/log.js"),
    ),
    (
        "/payload.js",
        ContentType::Javascript,
        include_bytes!("page/payload.js"),
    ),
    (
        "/records.js",
        ContentType::Javascript,
        include_bytes!("page/records.js"),
    ),
    (
        "/returned.js",
        ContentType::Javascript,
        include_bytes!("page/returned.js"),
    ),
    (
        "/rows.js",
        ContentType::Javascript,
        include_bytes!("page/rows.js"),
    ),
    (
        "/run.js",
        ContentType::Javascript,
        include_bytes!("page/run.js"),
    ),
    (
        "/scheme.js",
        ContentType::Javascript,
        include_bytes!("page/scheme.js"),
    ),
    (
        "/stats.js",
        ContentType::Javascript,
        include_bytes!("page/stats.js"),
    ),
    (
        "/steps.js",
        ContentType::Javascript,
        include_bytes!("page/steps.js"),
    ),
    // Hanken Grotesk, for the interface, as a Latin subset of its variable weights; its
    // licence, the SIL Open Font License, is beside it.
    (
        "/hanken-grotesk.woff2",
        ContentType::Woff2,
        include_bytes!("page/font/hanken-grotesk.woff2"),
    ),
    // JetBrains Mono, for what is machine-made, as a Latin subset of its variable weights; its
    // licence, the SIL Open Font License, is beside it.
    (
        "/jetbrains-mono.woff2",
        ContentType::Woff2,
        include_bytes!("page/font/jetbrains-mono.woff2"),
    ),
    (
        "/style.css",
        ContentType::Css,
        include_bytes!("page/style.css"),
    ),
    (
        "/talk.js",
        ContentType::Javascript,
        include_bytes!("page/talk.js"),
    ),
    (
        "/text.js",
        ContentType::Javascript,
        include_bytes!("page/text.js"),
    ),
    (
        "/timeline.js",
        ContentType::Javascript,
        include_bytes!("page/timeline.js"),
    ),
    (
        "/trace.js",
        ContentType::Javascript,
        include_bytes!("page/trace.js"),
    ),
];

/// The one script of [`FILES`] that is not a module: `index.html` runs it as a classic script,
/// before it draws, so a module's preload would fetch it a second time, as a module.
const CLASSIC_SCRIPT: &str = "/scheme.js";

/// The page's files, each with its form deflated ([`http::deflated`]).
pub(super) struct Page {
    /// The directory that the files but `/` are served below: `/` and the SHA-256 of their paths
    /// and bodies.
    dir: String,
    /// Each file of [`FILES`], by its order: its body as served, and its form deflated.
    files: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

impl Page {
    /// The page, each file deflated once, so at the level that makes it shortest.
    pub(super) fn new() -> Self {
        let mut digest = Sha256::new();
        let served = FILES.iter().filter(|(path, ..)| *path != "/");
        for (path, _, body) in served {
            digest.update(format!("{path}\0{}\0", body.len()));
            digest.update(body);
        }
        let digest: [u8; 32] = digest.finalize().into();
        let dir = format!("/{}", Sha256Digest::from(digest).hex());
        let files = FILES.iter().map(|(path, _, body)| {
            let body = if *path == "/" {
                entry(body, &dir)
            } else {
                body.to_vec()
            };
            let deflated = http::deflated(&body, CompressionLevel::UberCompression);
            (body, deflated)
        });
        let files: Vec<(Vec<u8>, Option<Vec<u8>>)> = files.collect();
        Self { dir, files }
    }

    /// The page's file at `path`, if it is one.
    pub(super) fn file(&self, path: &str) -> Option<Response> {
        let at = match path {
            "/" => "/",
            _ => path.strip_prefix(&self.dir).filter(|at| *at != "/")?,
        };
        let index = FILES.iter().position(|(path, ..)| *path == at)?;
        let (body, deflated) = &self.files[index];
        let file = Response::file(FILES[index].1, body.clone(), deflated.clone());
        Some(if at == "/" { file } else { file.immutable() })
    }
}

/// `index.html`, `body`, with each file of [`FILES`] that it names named below `dir`, and each
/// module preloaded, so that the browser asks for every module at once instead of a level of
/// imports at a time.
fn entry(body: &[u8], dir: &str) -> Vec<u8> {
    let mut entry = String::from_utf8_lossy(body).into_owned();
    let mut preloads = String::new();
    let served = FILES.iter().filter(|(path, ..)| *path != "/");
    for (path, content_type, _) in served {
        entry = entry.replace(&format!("\"{path}\""), &format!("\"{dir}{path}\""));
        if *content_type == ContentType::Javascript && *path != CLASSIC_SCRIPT {
            let _ = writeln!(
                preloads,
                "<link rel=\"modulepreload\" href=\"{dir}{path}\">"
            );
        }
    }
    entry
        .replacen("</head>", &format!("{preloads}</head>"), 1)
        .into_bytes()
}
