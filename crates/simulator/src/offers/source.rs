use lang::{Label, Loader};
use schema::sandbox::MAX_TRANSFER_BYTES;

use super::{Hardware, Request};

impl Request {
    pub(super) fn source(&self) -> String {
        let hardware = match &self.hardware {
            Hardware::Generic => "{}".to_owned(),
            Hardware::Flags(flags) => format!(r#"{{"cpu_features": {flags:?}}}"#),
            Hardware::Cpu(model) => {
                format!(r#"{{"cpu_model": "{model}", "cpu_features": ["avx2"]}}"#)
            }
            Hardware::Gpu(model, count) => {
                format!(r#"{{"gpu": {{"model": "{model}", "count": {count}}}}}"#)
            }
        };
        let peers = (0..self.companions)
            .map(|i| format!("peer{i}"))
            .collect::<Vec<_>>();
        let [a, b] = self.instances;
        let path = self.mount.unwrap_or_default();
        let (cpu, memory, transfer) = (self.cpu_millis, self.memory_mib, self.transfer);
        format!(
            r#"load("//judge.star", "judge")
NEEDS = {{"cpu_millis": {cpu}, "memory_bytes": {memory} * MiB}} | {hardware}
MOUNT = "{path}"
PEERS = {peers:?}
LIMIT = {transfer}
AGENTS = [("left", {a}, LIMIT), ("right", {b}, {MAX_TRANSFER_BYTES})]
{ENTRY}"#
        )
    }
}

pub(super) struct Files<'a>(pub &'a str);

impl Loader for Files<'_> {
    fn load(&mut self, file: &Label) -> Result<String, String> {
        if file == &Label::parse("//offers.star")? {
            return Ok(self.0.to_owned());
        }
        assert_eq!(file, &Label::parse("//judge.star")?);
        Ok("def judge(target, outputs):\n    return {}\n".to_owned())
    }
}

const ENTRY: &str = r#"
USER = {"uid": 1, "gid": 1}
IMAGE = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
FILES = [{"path": "model", "size": 0, "url": "https://assets.invalid/model", "sha256": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}]
ASSETS = [{"path": "/cache", "files": FILES}, {"path": MOUNT, "files": FILES}] if MOUNT else []
COMPANIONS = [{"name": name, "image": IMAGE, "user": USER, "cwd": "/"} for name in PEERS]
RUNNER = {
    "name": "lab", "user": USER, "image": IMAGE, "needs": NEEDS, "assets": ASSETS,
    "runtime": {"runner": {"cwd": "/", "companions": COMPANIONS}},
}
SMALL = {"cpu_millis": 125, "memory_bytes": 128 * MiB}
HOLDERS = [
    {
        "name": name, "user": USER, "image": IMAGE, "needs": SMALL,
        "runtime": {"agent": {
            "command": {"argv": ["agent"], "cwd": "/"},
            "finalize_grace_seconds": 0,
            "grants": [{"name": "test", "session": {
                "runner": "lab", "instance_seconds": 30, "instances": count, "transfer_bytes": limit,
            }}],
        }},
    }
    for name, count, limit in AGENTS
]
FINAL = {
    "name": "judge", "user": USER, "needs": SMALL,
    "image": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "runtime": {"target": {"cwd": "/"}},
}
ROLES = [RUNNER] + HOLDERS + [FINAL]
workflow(
    name = "offers", deadline_seconds = 60, roles = ROLES,
    final = {"target": "judge", "body": judge, "payload_max_bytes": KiB, "timeout_seconds": 30},
)
"#;
