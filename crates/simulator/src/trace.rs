//! Length-prefix the tags and bodies and use little-endian integers for times and IDs.
//! Keep the wire bytes out of JSON, especially for short reads of large outputs.

use std::collections::BTreeMap;
use std::time::Duration;

use runtime::{Observation, Simulation};
use serde::Serialize;
use sha2::Digest as _;
use stdx::reactor::Interest;

use super::Batch;

impl Batch {
    fn frame(&mut self, tag: &str, id: u64, body: &[u8]) {
        self.digest.update([u8::try_from(tag.len()).unwrap()]);
        self.digest.update(tag.as_bytes());
        self.digest.update(id.to_le_bytes());
        self.digest.update((body.len() as u64).to_le_bytes());
        self.digest.update(body);
    }

    pub(super) fn record(&mut self, tag: &str, value: impl Serialize) {
        self.frame(tag, 0, &serde_json::to_vec(&value).unwrap());
    }

    pub(super) fn hash(&mut self, at: Duration, observation: &Observation) {
        self.digest.update(at.as_nanos().to_le_bytes());
        match observation {
            Observation::Injected(fault) => self.record("fault", fault),
            Observation::WaitFailed { job, message } => self.record("wait-failed", (job, message)),
            Observation::JobRead(job) => self.frame("job-read", *job, &[]),
            Observation::JobEnded(job) => self.frame("job-ended", *job, &[]),
            Observation::JobWait { job, pending } => self.record("job-wait", (job, pending)),
            Observation::ReapCrash(at) => self.record("reap-crash", at),
            Observation::Reaped => self.frame("reaped", 0, &[]),
            Observation::Recovered { claims, published } => {
                self.record("recovered", (claims, published));
            }
            Observation::Truncated { before, after } => self.record("truncated", (before, after)),
            Observation::Create {
                id,
                sandbox,
                ops,
                by,
            } => self.record("create", (id, sandbox, ops, by)),
            Observation::Dispatch(name) => self.record("dispatch", name),
            Observation::Checkpoint(id) => self.frame("checkpoint", *id, &[]),
            Observation::CancelCreate(id) => self.frame("cancel-create", *id, &[]),
            Observation::Load { id, payload } => self.record("load", (id, payload)),
            Observation::Inspect(id) => self.frame("inspect", *id, &[]),
            Observation::Console(id) => self.frame("console", *id, &[]),
            Observation::FinalAck { slot, remaining } => {
                self.record("final-ack", (slot, remaining));
            }
            Observation::OutputSent { slot, index } => self.record("output-sent", (slot, index)),
            Observation::OutputRead {
                slot,
                index,
                receipt,
            } => self.record("output-read", (slot, index, receipt)),
            Observation::InspectorRead(id) => self.frame("inspector-read", *id, &[]),
            Observation::ModelRead {
                request,
                complete,
                bytes,
            } => self.record("model-read", (request, complete, bytes)),
            Observation::SandboxTurn(id) => self.frame("guest", *id, &[]),
            Observation::Accept(id) => self.frame("accept", *id, &[]),
            Observation::Read(id, data) => self.frame("read", *id, data),
            Observation::Write(id, data) => self.frame("write", *id, data),
            Observation::Blocked(id, Interest::Read) => self.frame("blocked-read", *id, &[]),
            Observation::Blocked(id, Interest::Write) => self.frame("blocked-write", *id, &[]),
            Observation::Blocked(id, Interest::Both) => self.frame("blocked-both", *id, &[]),
            Observation::UpstreamOpen {
                id,
                host,
                port,
                secure,
            } => self.record("upstream-open", (id, host, port, secure)),
            Observation::UpstreamRead(id, size) => {
                self.frame("upstream-read", *id, &(*size as u64).to_le_bytes());
            }
            Observation::UpstreamClose(id) => self.frame("upstream-close", *id, &[]),
            Observation::Append { line, durable } => {
                self.frame("append", u64::from(*durable), line);
            }
            Observation::Appended => self.frame("appended", 0, &[]),
            Observation::SyncFailed { durable } => self.record("sync-failed", durable),
            Observation::Synced => self.frame("synced", 0, &[]),
            Observation::Published => self.frame("published", 0, &[]),
            Observation::Close(id) => self.frame("close", *id, &[]),
            Observation::Delete(id) => self.frame("delete", *id, &[]),
            Observation::Deleted(id) => self.frame("deleted", *id, &[]),
            Observation::FinishWork => self.frame("finish-work", 0, &[]),
        }
    }

    pub(super) fn finish_trace(&mut self, report: &Simulation) {
        self.record("decisions", &report.events);
        self.record("replies", &report.replies);
        self.record(
            "result",
            (
                report.outcome.as_ref().err(),
                &report.cleanup_error,
                report.durable,
                &report.live,
                &report.deleted,
            ),
        );

        // Virtual record paths can contain host separators. Sort the slash-separated
        // components, and hash only receipts and the outcome. Appends cover the log.
        let mut records = BTreeMap::new();
        for (path, bytes) in &report.files {
            if path.ends_with(ownership::FILE)
                || path.ends_with("outcome.json")
                || path.ends_with("reaps.jsonl")
            {
                let name = path
                    .iter()
                    .map(|part| part.to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("/");
                assert!(records.insert(name, bytes).is_none());
            }
        }
        for (path, bytes) in records {
            self.frame("path", 0, path.as_bytes());
            self.frame("contents", 0, bytes);
        }
        self.frame("end", 0, &[]);
    }
}
