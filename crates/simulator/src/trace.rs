//! Length-prefix the tags and bodies and use little-endian integers for times and IDs.
//! Keep the wire bytes out of JSON, especially for short reads of large outputs.

use std::collections::BTreeMap;
use std::time::Duration;

use runtime::Observation::{Create, FinalAck, LocalRefusal, ModelRecord, Recovered, UpstreamRead};
use runtime::{Observation, Simulation};
use serde::Serialize;
use sha2::Digest as _;
use stdx::reactor::Interest;

use super::{Batch, Case, Fault, Platform, builder, record, task};

impl Batch {
    pub(super) fn built(&mut self, seed: u64, task: &task::Task) -> Duration {
        self.record("case", (seed, &task.builds, task.placed.workflow().ir()));
        for observation in &task.builds {
            match observation.event {
                builder::Event::Uploaded => self.config_uploads += 1,
                builder::Event::Lost => self.builder_retries += 1,
                builder::Event::Published => self.images_built += 1,
                builder::Event::Cached => self.build_cache_hits += 1,
                builder::Event::Contended => self.contended_locks += 1,
                _ => {}
            }
        }
        task.builds.last().unwrap().at
    }

    pub(super) fn trace(
        &mut self,
        report: &Simulation,
        started: Duration,
        by: Duration,
        case: &Case,
    ) {
        let fault = case.fault;
        let judge = case.judge();
        let fails_before_release = matches!(
            fault,
            Some(Fault::Publish | Fault::LoseLinkedVerdict | Fault::InterruptTransfer)
        );
        let log = match case.platform {
            Platform::Cloud(cloud) if cloud.registry_failure() => &[][..],
            _ => record::log(report, fault),
        };
        assert!(report.events.is_sorted_by_key(|e| e.0));
        self.events += report.events.len() as u64;
        let mut elapsed = Duration::ZERO;
        let mut written = Vec::new();
        let mut pending = None;
        let mut durable = 0;
        let mut published = false;
        self.record("observations", report.trace.len());
        for (at, observation) in &report.trace {
            assert!(*at >= elapsed && *at <= by);
            elapsed = *at;
            // The execution clock starts at zero after the build.
            self.hash(started + *at, observation);
            match observation {
                Observation::Append { line, durable } => {
                    assert!(pending.replace((*durable, line)).is_none());
                }

                Observation::Injected(Fault::Payload) => {
                    // The payload failed before the writer could append the receipt.
                    assert_eq!(pending.take().map(|(sync, _)| sync), Some(true));
                    assert_eq!(fault, Some(Fault::Payload));
                }
                Observation::Blocked(_, interest) => {
                    self.blocked_reads += u64::from(*interest == Interest::Read);
                    self.blocked_writes += u64::from(*interest == Interest::Write);
                }
                Observation::Appended | Observation::SyncFailed { .. } => {
                    let (sync, line) = pending.take().unwrap();
                    written.extend_from_slice(line);
                    if let Observation::SyncFailed { durable: before } = observation {
                        assert!(sync && fault == Some(Fault::Sync));
                        assert_eq!(*before, durable);
                    } else if sync {
                        durable = written.len();
                    }
                }
                Observation::Synced => durable = written.len(),
                // Recovery discards completed but unsynced writes such as an asset receipt.
                Observation::Recovered { .. } => written.truncate(durable),
                Observation::Published => {
                    assert!(!published && pending.is_none() && durable == written.len());
                    record::publication(report, &log[..durable], judge.job);
                    published = true;
                }
                Observation::Close(id) | Observation::Delete(id) | Observation::Deleted(id) => {
                    if *id == judge.slot && fails_before_release {
                        assert!(matches!(observation, Observation::Deleted(_)) && !published);
                    } else {
                        assert_eq!(*id == judge.slot, published);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(published, report.outcome.is_ok());
        assert_eq!(durable, report.durable);
        if pending.is_some() {
            assert!(report.outcome.is_err());
            assert_ne!(fault, Some(Fault::Sync));
        }
        assert_eq!(log, written);
        self.finish_trace(report);
    }

    pub(super) fn additional_run(&mut self, start: Duration, report: &Simulation) {
        for (at, observation) in &report.trace {
            self.hash(start + *at, observation);
        }
        self.finish_trace(report);
    }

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

    fn hash(&mut self, at: Duration, observation: &Observation) {
        self.digest.update(at.as_nanos().to_le_bytes());
        match observation {
            Observation::Injected(fault) => self.record("fault", fault),
            Observation::WaitFailed { job, message } => self.record("wait-failed", (job, message)),
            LocalRefusal { slot, message } => self.record("local-refusal", (slot, message)),
            Observation::JobRead(job) => self.frame("job-read", *job, &[]),
            Observation::JobEnded(job) => self.frame("job-ended", *job, &[]),
            Observation::JobWait { job, pending } => self.record("job-wait", (job, pending)),
            Observation::ReapCrash(at) => self.record("reap-crash", at),
            Observation::Reaped => self.frame("reaped", 0, &[]),
            Recovered { claims, published } => self.record("recovered", (claims, published)),
            Observation::Truncated { before, after } => self.record("truncated", (before, after)),
            Create {
                id,
                sandbox,
                ops,
                by,
            } => self.record("create", (id, sandbox, ops, by)),
            Observation::Dispatch(name) => self.record("dispatch", name),
            Observation::Checkpoint(id) => self.frame("checkpoint", *id, &[]),
            Observation::CancelCreate(id) => self.frame("cancel-create", *id, &[]),
            Observation::Load { id, payload } => self.record("load", (id, payload)),
            Observation::Loaded(id) => self.record("loaded", id),
            Observation::Stored(payload) => self.record("stored", payload),
            Observation::ModelBuffered(bytes) => self.record("model-buffered", bytes),
            ModelRecord { number, operation } => self.record("model-record", (number, operation)),
            Observation::Tree(operation) => self.record("tree", operation),
            Observation::Inspect(id) => self.frame("inspect", *id, &[]),
            Observation::Console(id) => self.frame("console", *id, &[]),
            FinalAck { slot, remaining } => self.record("final-ack", (slot, remaining)),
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
            Observation::Listener(id, op) => self.record("listener", (id, op)),
            Observation::Accept(id) => self.frame("accept", *id, &[]),
            Observation::Read(id, data) => self.frame("read", *id, data),
            Observation::Write(id, data) => self.frame("write", *id, data),
            Observation::Blocked(id, interest) => self.frame(blocked(*interest), *id, &[]),
            Observation::UpstreamOpen {
                id,
                host,
                port,
                secure,
            } => self.record("upstream-open", (id, host, port, secure)),
            UpstreamRead(id, n) => self.frame("upstream-read", *id, &(*n as u64).to_le_bytes()),
            Observation::UpstreamClose(id) => self.frame("upstream-close", *id, &[]),
            Observation::Append { line, durable } => self.frame("append", (*durable).into(), line),
            Observation::Appended => self.frame("appended", 0, &[]),
            Observation::SyncFailed { durable } => self.record("sync-failed", durable),
            Observation::Synced => self.frame("synced", 0, &[]),
            Observation::Publishing => self.frame("publishing", 0, &[]),
            Observation::VerdictLinked => self.frame("linked", 0, &[]),
            Observation::Published => self.frame("published", 0, &[]),
            Observation::Close(id) => self.frame("close", *id, &[]),
            Observation::Delete(id) => self.frame("delete", *id, &[]),
            Observation::Deleted(id) => self.frame("deleted", *id, &[]),
            Observation::ReleaseRecorded(id) => self.frame("release-recorded", *id, &[]),
            Observation::Reclaimed { provider, id } => self.record("reclaimed", (provider, id)),
            Observation::FinishWork => self.frame("finish-work", 0, &[]),
        }
    }

    fn finish_trace(&mut self, report: &Simulation) {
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

fn blocked(interest: Interest) -> &'static str {
    match interest {
        Interest::Read => "blocked-read",
        Interest::Write => "blocked-write",
        Interest::Both => "blocked-both",
    }
}
