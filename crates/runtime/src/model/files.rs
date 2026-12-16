//! One storage worker owns the open files across successive stream frames.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use route::Apart;
use schema::ir::Sha256Digest;
use serde_json::{Value, json};

use super::{Completion, Request, Start, Task, file_name, sha256};

pub(crate) trait Storage {
    type File;
    fn create(&mut self, name: &Path) -> io::Result<Self::File>;
    fn append(&mut self, file: &mut Self::File, bytes: &[u8]) -> io::Result<()>;
    fn prepare_items(&mut self) -> io::Result<()>;
    fn exists(&self, name: &Path) -> io::Result<bool>;
    fn link(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&mut self, name: &Path) -> io::Result<()>;
    fn sync(&mut self, file: &Self::File) -> io::Result<()>;
}

pub(crate) struct Service<S: Storage> {
    pub(crate) storage: S,
    open: BTreeMap<u64, Recording<S::File>>,
}

impl<S: Storage> Service<S> {
    pub(crate) fn new(storage: S) -> Self {
        Self {
            storage,
            open: BTreeMap::new(),
        }
    }

    pub(crate) fn execute(&mut self, Request { number, task }: Request) -> Completion {
        let storage = &mut self.storage;
        match task {
            Task::Start(start) => {
                let recording = Recording::open(storage, number, start);
                assert!(self.open.insert(number, recording).is_none());
            }
            Task::Data(bytes) => {
                let Some(recording) = self.open.get_mut(&number) else {
                    unreachable!("the writer consumes model requests and their data in order")
                };
                recording.response(storage, &bytes);
            }
            Task::Finish => {
                let Some(recording) = self.open.remove(&number) else {
                    unreachable!("the writer ends each model request exactly once")
                };
                return recording.finish(storage);
            }
        }
        Completion::Written
    }
}

struct Recording<F> {
    number: u64,
    request: Part<F>,
    response: Part<F>,
    body: Body,
    dropped_headers: Vec<String>,
    failed: Option<String>,
    notes: Vec<String>,
}

struct Body {
    bytes: u64,
    sha256: Sha256Digest,
    items: Option<(&'static str, usize)>,
    whole: Vec<&'static str>,
}

struct Part<F> {
    name: &'static str,
    file: Option<F>,
    bytes: u64,
}

impl<F> Part<F> {
    fn append(
        &mut self,
        storage: &mut impl Storage<File = F>,
        number: u64,
        bytes: &[u8],
        failed: &mut Option<String>,
    ) {
        if bytes.is_empty() || failed.is_some() {
            return;
        }
        let written = match &mut self.file {
            Some(file) => storage.append(file, bytes),
            None => storage
                .create(Path::new(&file_name(number, self.name)))
                .and_then(|made| storage.append(self.file.insert(made), bytes)),
        };
        match written {
            Ok(()) => self.bytes += bytes.len() as u64,
            Err(error) => *failed = Some(format!("{} {error}", self.name)),
        }
    }
}

impl<F> Recording<F> {
    fn open(storage: &mut impl Storage<File = F>, number: u64, start: Start) -> Self {
        let Start {
            body,
            apart,
            dropped,
        } = start;
        let part = |name| Part {
            name,
            file: None,
            bytes: 0,
        };
        let mut recording = Self {
            number,
            request: part("request"),
            response: part("response"),
            body: Body {
                bytes: body.len() as u64,
                sha256: sha256(&body),
                items: None,
                whole: Vec::new(),
            },
            dropped_headers: dropped,
            notes: Vec::new(),
            failed: None,
        };
        let split = apart.and_then(|apart| recording.kept_apart(storage, &body, apart));
        recording.request.append(
            storage,
            number,
            split.as_deref().unwrap_or(&body),
            &mut recording.failed,
        );
        recording
    }

    fn response(&mut self, storage: &mut impl Storage<File = F>, bytes: &[u8]) {
        self.response
            .append(storage, self.number, bytes, &mut self.failed);
    }

    /// `body` with its conversation's items and its whole fields replaced by their digests, once
    /// each is kept in `model/items`. `None` if `body` is no JSON object or an item couldn't be
    /// kept, and the body is kept as it is.
    fn kept_apart(
        &mut self,
        storage: &mut impl Storage<File = F>,
        body: &[u8],
        apart: Apart,
    ) -> Option<Vec<u8>> {
        let Ok(Value::Object(mut fields)) = serde_json::from_slice(body) else {
            return None;
        };
        storage.prepare_items().ok()?;
        let mut new = 0;
        let items = match fields.get_mut(apart.conversation) {
            Some(Value::Array(items)) => {
                for item in items.iter_mut() {
                    *item = self.kept_item(storage, &mut new, item)?;
                }
                Some((apart.conversation, items.len()))
            }
            _ => None,
        };
        let mut whole = Vec::new();
        for &field in apart.whole {
            if let Some(value) = fields.get_mut(field) {
                *value = self.kept_item(storage, &mut new, value)?;
                whole.push(field);
            }
        }
        self.body.items = items;
        self.body.whole = whole;
        Some(Value::Object(fields).to_string().into_bytes())
    }

    fn kept_item(
        &mut self,
        storage: &mut impl Storage<File = F>,
        new: &mut usize,
        value: &Value,
    ) -> Option<Value> {
        // The body went upstream as `serde_json` writes it, so each item is written alike, and the
        // body rebuilt from the items' text is the body that went.
        let text = value.to_string();
        let digest = sha256(text.as_bytes());
        let path = Path::new("items").join(digest.hex());
        if !storage.exists(&path).ok()? {
            // Reused items do not count against the request's split limit.
            const MAX_NEW_ITEMS: usize = 64;
            if *new >= MAX_NEW_ITEMS {
                return None;
            }
            *new += 1;
            self.publish(storage, &path, text.as_bytes()).ok()?;
        }
        Some(Value::String(digest.as_str().to_owned()))
    }

    fn publish(
        &mut self,
        storage: &mut impl Storage<File = F>,
        path: &Path,
        text: &[u8],
    ) -> io::Result<()> {
        // A reader can follow the digest as soon as it appears. Never expose
        // the partial file or replace another publisher's completed item.
        let partial = Path::new("items").join(format!(".{}.partial", self.number));
        let mut file = storage.create(&partial)?;
        let linked = storage
            .append(&mut file, text)
            .and_then(|()| storage.link(&partial, path));
        let removed = storage.remove(&partial);
        match linked {
            Ok(()) => self.sync(storage, &file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        removed
    }

    fn sync(&mut self, storage: &mut impl Storage<File = F>, file: &F) {
        if let Err(error) = storage.sync(file) {
            self.notes.push(format!("syncing it failed: {error}"));
        }
    }

    /// The `kept` of the exchange's `model_answered` line: `request` and `response`, each present
    /// if the exchange wrote the file and holding its `bytes`. A request that the route read has
    /// also its `body_bytes` and `body_sha256`, those of the whole body as it went upstream;
    /// `items`, the conversation's `field` and `count`; `whole`, the fields kept whole, in their
    /// API's order; and `dropped_headers`.
    fn kept(&self) -> Value {
        let mut kept = json!({});
        for part in [&self.request, &self.response] {
            if part.file.is_some() {
                kept[part.name] = json!({ "bytes": part.bytes });
            }
        }
        if let Some(request) = kept.get_mut("request") {
            let Body {
                bytes,
                sha256,
                items,
                whole,
            } = &self.body;
            request["body_bytes"] = json!(bytes);
            request["body_sha256"] = json!(sha256.hex());
            if let Some((field, count)) = items {
                request["items"] = json!({ "field": field, "count": count });
            }
            if !whole.is_empty() {
                request["whole"] = json!(whole);
            }
            if !self.dropped_headers.is_empty() {
                request["dropped_headers"] = json!(self.dropped_headers);
            }
        }
        kept
    }

    fn finish(mut self, storage: &mut impl Storage<File = F>) -> Completion {
        let kept = self.kept();
        self.notes.extend(self.failed.take());
        for file in [self.request.file.take(), self.response.file.take()]
            .into_iter()
            .flatten()
        {
            self.sync(storage, &file);
        }
        Completion::Finished {
            kept,
            notes: self.notes,
        }
    }
}
