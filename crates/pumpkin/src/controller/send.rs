//! Sending a run's job to the controller. The task's files go by content to the controller's
//! store, and a command starts the job from them.
//!
//! The controller says which blobs of the task's manifest its store lacks, and only those are
//! sent, each from its held offset. Large task uploads can use several links.
//! After a cut, the next store query finds which complete frames arrived.
//!
//! The start request sends this machine's settings and keys on the link's standard input. The
//! controller writes them to the job's directory in tmpfs and starts its systemd unit, which
//! outlives the connection.

mod upload;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use provider::RunTag;
use schema::workflow::Workflow;
use stdx::Context as _;
use stdx::process::{Bound, Echo, Environment, Failure, Run};

use super::linking::Build;
use super::{Name, Reached, SHORT_TIMEOUT};
use crate::link::{JobStart, StartAnswer, StartRequest};
use crate::manifest::store::Missing;
use crate::{config, manifest, say};

// How often a send says how much it has sent: often enough that a person sees a send move, and
// seldom enough that a log of a send of minutes keeps a few lines of it. BuildKit's plain progress
// likewise says a step's count again only once it has moved 5%, or 5 s have passed:
// https://github.com/moby/buildkit/blob/1d510a3097d9fbd85a42d162d42c3a79eda1f795/util/progress/progressui/printer.go#L93-L101
const PROGRESS: Duration = Duration::from_secs(15);

/// A task's git repository, as this machine sends it to the controller.
pub(super) struct Tree {
    /// The files the task reaches, by content.
    hashed: manifest::Hashed,
    /// The entry's path below the repository's top.
    entry: String,
    /// The repository's name, the top's own as `plain` gives it, which its trees on the
    /// controller are below.
    repo: String,
    /// The task's workflow, as checking it gave it, which isn't sent.
    pub(super) workflow: Workflow,
}

/// Hashes every file below the paths that the task reaches in its repository, whether git tracks
/// it, ignores it or neither.
pub(super) fn tree(entry: &crate::star::Entry, args: &lang::Args) -> Result<Tree, String> {
    let path = fs::canonicalize(entry.path()).context(entry.path())?;
    let dir = path.parent().unwrap_or(Path::new("/"));
    let git = |dir: &Path, args: &[&str]| {
        let mut git = stdx::process::command("git", Environment::Only(&["HOME", "PATH"]));
        git.arg("-C").arg(dir).args(args);
        // Named by its subcommand, which `-C` comes before.
        let name = format!("git {}", args[0]);
        let how = Run::new(Bound::Within(SHORT_TIMEOUT), Echo::Silent).named(&name);
        stdx::process::run(&mut git, how).map(|output| output.stdout)
    };
    let top = git(dir, &["rev-parse", "--show-toplevel"]).map_err(|failure| match failure {
        Failure::Exited { .. } => format!(
            "{entry}: {}: a run on the controller sends the entry's git repository: put it in one",
            failure.unadvised()
        ),
        Failure::Unstarted { .. } | Failure::Unwatched { .. } | Failure::Unended { .. } => {
            format!("{entry}: {failure}")
        }
    })?;
    let top = Path::new(OsStr::from_bytes(top.strip_suffix(b"\n").unwrap_or(&top)));
    let top = fs::canonicalize(top).context(top.display())?;
    let below = path.strip_prefix(&top).map_err(|_| {
        format!(
            "{entry}: {} is outside its git repository, {}: put the entry in the repository",
            path.display(),
            top.display()
        )
    })?;
    let below = below.to_str().ok_or_else(|| {
        format!(
            "{entry}: its path below the git repository isn't UTF-8: rename it so it can be sent \
             to the controller"
        )
    })?;
    let reach = match crate::star::reached(entry, args)? {
        Ok(reach) => reach,
        Err(problems) => return Err(crate::task_problems(entry, &problems)),
    };
    let pathspecs = pathspecs(entry, &reach.root, &reach.paths, &top)?;
    // Without `--exclude-standard`, `--others` lists the files that git ignores too: a file that a
    // script made where the task reaches, and that git ignores, is the task's all the same, as
    // cargo packages what `include` names whatever git ignores:
    // https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/doc/book/src/reference/manifest.md#L400-L409
    let mut listing = vec!["ls-files", "-z", "--cached", "--others", "--"];
    listing.extend(pathspecs.iter().map(String::as_str));
    let files = git(&top, &listing).map_err(|failure| failure.to_string())?;
    let hashed = manifest::hash(&top, &files)?;
    let name = top
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let repo = plain(&name);
    Ok(Tree {
        hashed,
        entry: below.to_owned(),
        repo,
        workflow: reach.workflow,
    })
}

/// `name` with each character that isn't ASCII alphanumeric or one of `._-` made `_`, to be a
/// directory's name.
fn plain(name: &str) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    name.chars()
        .map(|c| if kept(c) { c } else { '_' })
        .collect()
}

/// A pathspec of git's for each path that checking the task whose entry is `entry` reached,
/// `reached` below its `root`, each a file or a directory, that names it below `top`, the
/// repository's top, and nothing else.
fn pathspecs(
    entry: &crate::star::Entry,
    root: &Path,
    reached: &BTreeSet<String>,
    top: &Path,
) -> Result<Vec<String>, String> {
    // At or below the top, unless the marker is above the repository that holds the entry.
    let prefix = root.strip_prefix(top).map_err(|_| {
        format!(
            "{entry}: the task's root, {}, is above its git repository, {}, which is all that a \
             run on the controller is sent: put the root's `{}` in the repository",
            root.display(),
            top.display(),
            crate::star::MARKER
        )
    })?;
    let prefix = prefix.to_string_lossy();
    // `literal`, so that no character of a path is a wildcard; `.` names the whole top.
    let spec = |path: &str| match (prefix.as_ref(), path) {
        ("", "") => ".".to_owned(),
        ("", path) | (path, "") => format!(":(literal){path}"),
        (prefix, path) => format!(":(literal){prefix}/{path}"),
    };
    // The entry is reached, so there is a path at least, and git lists every file without one.
    assert!(!reached.is_empty(), "checking a task reaches its entry");
    Ok(reached.iter().map(|path| spec(path)).collect())
}

/// Sends the task's `tree` and the client's configuration, keys and Modal configuration to the
/// controller. Then it starts the job `id` there, which runs the task with `args`.
/// The keys go on the connection's standard input, to the job's directory in tmpfs, and are not
/// stored.
pub(super) fn send(
    reached: &mut Reached,
    client: &config::Client,
    id: &RunTag,
    tree: &Tree,
    args: &lang::Args,
) -> Result<Build, String> {
    let build = Build::of_this("expected to send it to the controller to run the job")?;
    let (sent, keys) = client.sent();
    let mut body = Vec::new();
    let mut key_bytes = Vec::new();
    for key in keys {
        let read = fs::read(&key).map_err(|error| {
            format!(
                "the key file {} can't be read ({error}): put the key there",
                key.display()
            )
        })?;
        key_bytes.push(read.len());
        body.extend(read);
    }
    let modal = client.modal_file()?;
    let modal_bytes = modal.as_ref().map(Vec::len);
    if let Some(modal) = modal {
        body.extend(modal);
    }
    let start = JobStart {
        id: id.as_str().to_owned(),
        repo: tree.repo.clone(),
        tree: tree.hashed.manifest.name(),
        install: build.hashed.manifest.name(),
        words: crate::arg_flags(args)
            .chain(["--".to_owned(), tree.entry.clone()])
            .collect(),
        sent,
        key_bytes,
        modal_bytes,
    };
    let request = StartRequest::encode(&start, &mut body)?;
    let mut left = None;
    match reached.carrying_on(
        &build,
        "starting the job",
        |reached, linked, at, advanced| {
            let peer = (&build, at);
            upload::send(linked, reached, &tree.hashed, peer, &mut left, advanced)?;
            linked.ask_with_body(reached, request, &body)
        },
    )?? {
        StartAnswer::Started { unrecorded } => {
            if let Some(unrecorded) = unrecorded {
                say(unrecorded);
            }
            Ok(build)
        }
        StartAnswer::AlreadyStarted => Ok(build),
        StartAnswer::Unconfirmed { message } => Err(message),
    }
}

fn holds(name: &Name, manifest: &manifest::Manifest, missing: &[Missing], bytes: u64) -> String {
    let files = manifest.entries().len();
    if missing.is_empty() {
        return format!("controller `{name}` holds all {files} of the task's files");
    }
    let digests: BTreeSet<_> = missing.iter().map(|blob| &blob.digest).collect();
    let count = manifest
        .entries()
        .iter()
        .filter(|entry| digests.contains(&entry.digest))
        .count();
    let which = if count == files {
        format!("all {files} of the task's files")
    } else {
        format!("{count} of the task's {files} files")
    };
    format!(
        "controller `{name}` lacks {which}: sending {}",
        crate::size(bytes)
    )
}

fn counting(name: &Name, bytes: u64) -> impl FnMut(u64) + '_ {
    let began = Instant::now();
    let mut next = began + PROGRESS;
    let mut sent = 0;
    move |count| {
        sent += count;
        let now = Instant::now();
        if now >= next {
            say(progress(name, sent, bytes, now - began));
            next = now + PROGRESS;
        }
    }
}

// What is done out of a total, like Modal's count of a mount's uploaded files out of the files it
// has seen so far:
// https://github.com/modal-labs/modal-client/blob/e2b9471f55b160328439a347c117f87a21ac7b69/py/modal/mount.py#L599
fn progress(name: &Name, sent_bytes: u64, size_bytes: u64, elapsed: Duration) -> String {
    let rate = u128::from(sent_bytes) * 1000 / elapsed.as_millis().max(1);
    format!(
        "sent {} of {} to controller `{name}`, at {}/s",
        crate::size(sent_bytes),
        crate::size(size_bytes),
        crate::size(u64::try_from(rate).unwrap_or(u64::MAX))
    )
}
