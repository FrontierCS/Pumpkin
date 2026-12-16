//! The workload the competing drivers evaluate, build and run.

use std::collections::BTreeMap;

use containerd_provider::{HOST, Simulated};
use lang::{Args, Bounds, Label, Loader};
use placement::Placed;
use schema::ir::Name;
use schema::workflow::Class;
use serde::Serialize;

use super::{bodies, builder};

pub(super) const ROLES: [&str; 3] = ["solver", "alternate", "baseline"];

pub(super) fn single(provider: &dyn provider::Simulated) -> provider::simulation::Providers<'_> {
    BTreeMap::from([(Name::from_static("sim"), provider)])
}

impl Loader for Workload {
    fn load(&mut self, file: &Label) -> Result<String, String> {
        if file == &Label::parse("//task.star")? {
            return Ok(self.entry());
        }
        assert_eq!(file, &Label::parse("//verify.star")?);
        Ok(r#"def _copy(runner: Runner, source, destination, role, relayed, timed):
    if timed:
        result = runner.run(["sleep", "3600"], timeout_seconds = 1)
        if result["end"] != "timed_out":
            fail("expected the runner command to time out")
    if relayed:
        runner.put(source, "/work/via", container = "first")
        runner.get("/work/via", destination + "-via", container = "first")
        source = destination + "-via/" + role
    container = "second" if relayed else "main"
    runner.put(source, "/work/input", container = container)
    runner.get("/work/input", destination, container = container)

def _score(target, role, payload, leased, relayed, timed):
    if payload == None:
        return None
    path = "/workspace/" + role
    target.put(path, payload)
    if leased:
        destination = "/workspace/returned-" + role
        target.with_runner("copy", _copy, path, destination, role, relayed, timed)
        path = destination + "/" + role
    vertices = target.get(path).split("\n")[0]
    if vertices in ["1010", "1001", "0101"]:
        return 2
    if vertices in ["1000", "0100", "0010", "0001"]:
        return 1
    return 0

def post(target: Target, payload: Payload):
    target.put("/workspace/message", payload)
    return {"author": target.caller(), "echo": target.capture(["cat"], stdin = payload)}

def recall(target: Target, payload: Payload):
    return {"read": target.get("/workspace/message")}

def final_call(target: Target, outputs, *, leased, relayed, timed):
    return {role: _score(target, role, payload, leased, relayed, timed) for role, payload in outputs.items()}
"#
        .into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Profile {
    Hello,
    FrontierCs,
    Boundary,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Workload {
    pub(super) profile: Profile,
    pub(super) agents: usize,
    pub(super) missing_workspace: bool,
    pub(super) limit: usize,
    pub(super) deadline: u64,
    pub(super) grace: u64,
}

type Capacity = fn(&[Vec<provider::Role>]) -> Result<(), String>;

pub(super) struct Offer {
    pub(super) classes: BTreeMap<Name, Class>,
    pub(super) policy: placement::Policy,
    pub(super) capacity: Option<Capacity>,
}

impl Offer {
    pub(super) fn local() -> BTreeMap<Name, Self> {
        Self {
            classes: BTreeMap::from([(HOST.class, Simulated::class())]),
            policy: HOST.policy,
            capacity: Some(Simulated::fits),
        }
        .alone()
    }

    pub(super) fn alone(self) -> BTreeMap<Name, Self> {
        BTreeMap::from([(Name::from_static("sim"), self)])
    }

    pub(super) fn view(&self) -> placement::Offer<'_> {
        placement::Offer {
            classes: &self.classes,
            policy: self.policy,
        }
    }

    pub(super) fn fits(&self, phases: &[Vec<provider::Role>]) -> Result<(), String> {
        self.capacity.map_or(Ok(()), |check| check(phases))
    }
}

pub(super) fn load<F: Loader>(
    files: F,
    entry: &Label,
    args: &Args,
) -> Result<bodies::Task<F>, lang::Problems> {
    bodies::load(files, entry, args, |_, recipe, contexts| {
        builder::recipe(recipe, contexts)
    })
    .unwrap()
}

pub(super) fn place<F>(
    task: bodies::Task<F>,
    offers: BTreeMap<Name, Offer>,
) -> bodies::Task<F, Placed> {
    let (task, selected) = task.place(offers, Offer::view).unwrap();
    bodies::capacity(&task.workflow, &selected, Vec::new(), Offer::fits).unwrap();
    task
}

pub(super) struct Task {
    pub(super) store: super::registry::Store,
    pub(super) placed: Placed,
    pub(super) sources: bodies::Sources,
    pub(super) builds: Vec<builder::Observation>,
}

impl Workload {
    pub(super) fn hello(agents: usize) -> Self {
        Self {
            profile: Profile::Hello,
            agents,
            missing_workspace: false,
            limit: 1024,
            deadline: 300,
            grace: 30,
        }
    }

    pub(super) fn draw(b: &[u8]) -> Self {
        // The single-agent shapes use the final output sizes, limits and timings of
        // recorded Hello and FrontierCS runs. The sampling weights are for coverage.
        match b[8] {
            0..=15 => Self::hello(1),
            16..=31 => Self {
                profile: Profile::FrontierCs,
                agents: 1,
                missing_workspace: false,
                limit: 1 << 20,
                deadline: 18_000,
                grace: 60,
            },
            _ => Self {
                profile: Profile::Boundary,
                agents: 1 + usize::from(b[8]) % 3,
                missing_workspace: b[12] < 20,
                limit: match b[9] {
                    0..=31 => 5,
                    32..=95 => 32,
                    96..=159 => 128,
                    160..=231 => 512,
                    232..=254 => 4096,
                    _ => 16_384,
                },
                deadline: if b[13] < 64 { 1 } else { 18_000 },
                grace: if b[14] < 32 { 0 } else { 60 },
            },
        }
    }

    fn entry(self) -> String {
        let names = &ROLES[..self.agents];
        let missing = if self.missing_workspace {
            names[self.agents - 1]
        } else {
            ""
        };
        let names = serde_json::to_string(names).unwrap();
        let (agent_cpu, agent_mib, judge_cpu, judge_mib, timeout) = match self.profile {
            Profile::Hello => (500, 256, 500, 256, 60),
            Profile::FrontierCs => (1000, 512, 2000, 4096, 181),
            Profile::Boundary => (8000, 32768, 8000, 2048, 120),
        };
        format!(
            r#"load("//verify.star", "final_call", "post", "recall")
NAMES = {names}
MISSING = "{missing}"
DEADLINE = {}
GRACE = {}
LIMIT = {}
AGENT_CPU = {agent_cpu}
AGENT_MIB = {agent_mib}
JUDGE_CPU = {judge_cpu}
JUDGE_MIB = {judge_mib}
TIMEOUT = {timeout}
{ENTRY}"#,
            self.deadline, self.grace, self.limit
        )
    }

    pub(super) fn prepare(
        self,
        competition: builder::Competition,
        args: &Args,
        offers: BTreeMap<Name, Offer>,
        overlap: impl FnOnce(&mut builder::Builds<'_>, &bodies::Sources, &Args),
    ) -> Task {
        let entry = Label::parse("//task.star").unwrap();
        let task = place(load(self, &entry, args).unwrap(), offers);
        let options: Vec<_> = args
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let alternate = Args::parse(
            options
                .iter()
                .map(String::as_str)
                .chain(["variant=alternate"]),
        )
        .unwrap();
        let built = builder::check(
            competition,
            task.workflow,
            task.plan,
            |same| {
                let args = if same { args } else { &alternate };
                lang::evaluate(&entry, &mut &task.sources, args, Bounds::WORKFLOW).unwrap()
            },
            |builds, same| overlap(builds, &task.sources, if same { args } else { &alternate }),
        );
        Task {
            store: built.store,
            placed: built.placed,
            sources: task.sources,
            builds: built.trace,
        }
    }
}

const ENTRY: &str = r#"
BASE = image("base/Dockerfile", context = "//images")
SOLVER = image(
    "solver/Dockerfile",
    context = "//images",
    contexts = {"base": BASE},
    args = {"VARIANT": arg("variant", str, default = "primary")},
)
JUDGE = image("judge/Dockerfile", context = "//images")

WORKSPACE = [{"path": "/workspace", "mode": "0755"}]
ROUTED = arg("routed", bool, default = False)
MODEL = {"model": [{"api": "generate_content", "models": ["gemini"]}]}
SHARED = arg("shared", bool, default = False)
BOARD = [{
    "name": "board",
    "image": SOLVER,
    "user": {"uid": 10001, "gid": 10001},
    "needs": {"cpu_millis": 500, "memory_bytes": 256 * MiB},
    "runtime": {"target": {"cwd": "/workspace", "lifetime": "work_phase"}},
}] if SHARED else []
JOBS = [{"name": name, "job": {
    "target": "board",
    "body": body,
    "payload_max_bytes": LIMIT,
    "call_timeout_seconds": 10,
    "calls": 1,
}} for name, body in [("post", post), ("recall", recall)]]
ASSETS = [{"path": "/opt/model", "files": [{
    "path": "weights",
    "url": "https://assets.invalid/weights",
    "size": 6,
    "sha256": "sha256:5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03",
}]}] if arg("asset", bool, default = False) else []
OUTPUTS = [
    {"name": "final", "output": "submit"},
    {"name": "save", "output": "save"},
    {"name": "finish", "output": "finish"},
]
MIXED = arg("mixed", bool, default = False)
AGENTS = [
    {
        "name": name,
        "image": SOLVER,
        "assets": ASSETS,
        "user": {"uid": 10001, "gid": 10001},
        "needs": {"cpu_millis": AGENT_CPU, "memory_bytes": (34816 if MIXED and name == NAMES[0] else AGENT_MIB) * MiB},
        "runtime": {"agent": {
            "command": {"argv": ["/usr/local/bin/pumpkin-fake-agent"], "cwd": "/workspace"},
            "dirs": ([] if name == MISSING else WORKSPACE) + [
                {"path": "/workspace/.codex", "mode": "0700"},
                {"path": "/workspace/.tmp", "mode": "0700"},
            ],
            "files": [{
                "path": "/workspace/.codex/config.toml",
                "mode": "0600",
                "content": "model = \"gpt-6-astra\"\n",
            }],
            "stdin": "Give an independent set of the path 1-2-3-4 as four bits on the first line.",
            "egress": MODEL if ROUTED and name == NAMES[0] else {},
            "grants": OUTPUTS + (JOBS if SHARED and name == NAMES[0] else []),
            "finalize_grace_seconds": GRACE,
        }},
    }
    for name in NAMES
]

LEASED = arg("leased", bool, default = False)
RELAYED = arg("relayed", bool, default = False)
TIMED = arg("timed", bool, default = False)
COMPANIONS = [
    {"name": name, "image": JUDGE if name == "second" else SOLVER, "user": {"uid": 10002, "gid": 10002}, "cwd": "/work"}
    for name in ["first", "second"]
] if RELAYED else []
RUNNERS = [{
    "name": "worker",
    "image": SOLVER,
    "user": {"uid": 10001, "gid": 10001},
    "needs": {"cpu_millis": 500, "memory_bytes": (34816 if MIXED else 256) * MiB},
    "runtime": {"runner": {"cwd": "/work", "companions": COMPANIONS}},
}] if LEASED else []
SESSIONS = [{"name": "copy", "session": {
    "runner": "worker",
    "instances": 1,
    "instance_seconds": 60,
    "commands": (4 if RELAYED else (3 if TIMED else 2)) * len(NAMES),
    "transfer_bytes": LIMIT,
}}] if LEASED else []

workflow(
    name = "example/task",
    deadline_seconds = DEADLINE,
    roles = AGENTS + BOARD + RUNNERS + [{
        "name": "final_judge",
        "image": JUDGE,
        "user": {"uid": 65532, "gid": 65532},
        "needs": {"cpu_millis": JUDGE_CPU, "memory_bytes": JUDGE_MIB * MiB},
        "runtime": {"target": {
            "cwd": "/pumpkin/home",
            "env": ["MODE=eval", "DATASET=/data/eval.json"],
            "sessions": SESSIONS,
        }},
    }],
    final = {
        "target": "final_judge",
        "body": final_call,
        "keywords": {"leased": LEASED, "relayed": RELAYED, "timed": TIMED},
        "payload_max_bytes": LIMIT,
        "timeout_seconds": TIMEOUT,
    },
)
"#;
