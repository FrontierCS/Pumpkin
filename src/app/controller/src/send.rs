mod upload;

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};

use controller_protocol::link::store::Missing;
use controller_protocol::link::{JobStart, MAX_REQUEST_BODY_BYTES, StartAnswer, StartRequest};
use controller_protocol::manifest;
use provider::RunTag;
use schema::words::size;
use schema::workflow::Workflow;
use voice::say;

use super::linking::Build;
use super::{Name, Reached};
use crate::hashed::{self, Hashed};

// How often a send says how much it has sent: often enough that a person sees a send move, and
// seldom enough that a log of a send of minutes keeps a few lines of it. BuildKit's plain progress
// likewise says a step's count again only once it has moved 5%, or 5 s have passed:
// https://github.com/moby/buildkit/blob/1d510a3097d9fbd85a42d162d42c3a79eda1f795/util/progress/progressui/printer.go#L93-L101
const PROGRESS: Duration = Duration::from_secs(15);

pub struct Tree {
    hashed: Hashed,
    entry: String,
    project: String,
    operator_entry: String,
    pub workflow: Workflow,
}

pub fn tree(entry: &task::Entry, args: &task::Args) -> Result<Tree, String> {
    let reach = match task::reached(entry, args)? {
        Ok(reach) => reach,
        Err(problems) => return Err(task::problems(entry, &problems)),
    };
    let project = reach.root.file_name().map_or_else(
        || "root".to_owned(),
        |name| {
            name.to_string_lossy()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "._-".contains(c) {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        },
    );
    Ok(Tree {
        hashed: hashed::hash(&reach.root, reach.inputs)?,
        entry: reach.entry,
        operator_entry: workspace::absolute_utf8(entry.path(), "the entry")?,
        project,
        workflow: reach.workflow,
    })
}

fn operator_args(
    client: &config::Client,
    args: &task::Args,
    entry: &str,
) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    if let Some(path) = &client.config {
        words.extend([
            "--config".to_owned(),
            workspace::absolute_utf8(path, "the configuration")?,
        ]);
    }
    words.extend([
        "--controller".to_owned(),
        client.controller.name.to_string(),
    ]);
    words.extend(task::arg_flags(args));
    words.push(entry.to_owned());
    Ok(words)
}

pub fn send(
    reached: &mut Reached,
    client: &config::Client,
    id: &RunTag,
    tree: &Tree,
    args: &task::Args,
) -> Result<Build, String> {
    let build = Build::of_this()?;
    let mut sent = client.sent(&tree.workflow)?;
    let mut body = Vec::new();
    let mut file_bytes = Vec::new();
    for (_, file) in sent.files() {
        // Only the controller knows which providers the run uses.
        let read = fs::read(&*file).inspect_err(|error| {
            say(format_args!(
                "{}, which {} names, can't be read ({error}): the run fails if it needs it",
                file.display(),
                client.path.display()
            ));
        });
        file_bytes.push(read.as_ref().ok().map(Vec::len));
        body.extend(read.into_iter().flatten());
    }
    let start = JobStart {
        id: id.clone(),
        project: tree.project.clone(),
        operator_args: operator_args(client, args, &tree.operator_entry)?,
        tree: manifest::sha256(&tree.hashed.text),
        install: build.digest.clone(),
        words: task::arg_flags(args)
            .chain(["--".to_owned(), tree.entry.clone()])
            .collect(),
        sent,
        file_bytes,
    };
    let request = StartRequest::encode(&start, &mut body)?;
    if body.len() > MAX_REQUEST_BODY_BYTES {
        return Err(format!(
            "the keys, logins and programs that {} names for the run hold {}, and a job takes {} \
             along: name a large program by its address, which the controller fetches",
            client.path.display(),
            size(body.len() as u64),
            size(MAX_REQUEST_BODY_BYTES as u64)
        ));
    }
    let mut left = None;
    match reached.carrying_on(&build, "starting the job", |reached, linked, advanced| {
        upload::send(linked, reached, &tree.hashed, &build, &mut left, advanced)?;
        linked.ask_with_body(reached, request, &body)
    })?? {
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
    let files = manifest.files().count();
    if missing.is_empty() {
        return format!("controller `{name}` holds all {files} of the task's files");
    }
    let digests: BTreeSet<_> = missing.iter().map(|blob| &blob.digest).collect();
    let count = manifest
        .files()
        .filter(|(_, blob)| digests.contains(&blob.digest))
        .count();
    let which = if count == files {
        format!("all {files} of the task's files")
    } else {
        format!("{count} of the task's {files} files")
    };
    format!("controller `{name}` lacks {which}: sending {}", size(bytes))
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

fn progress(name: &Name, sent_bytes: u64, size_bytes: u64, elapsed: Duration) -> String {
    let rate = u128::from(sent_bytes) * 1000 / elapsed.as_millis().max(1);
    format!(
        "sent {} of {} to controller `{name}`, at {}/s",
        size(sent_bytes),
        size(size_bytes),
        size(u64::try_from(rate).unwrap_or(u64::MAX))
    )
}
