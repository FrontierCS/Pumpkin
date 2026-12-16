//! An independent task per seed checks generated expressions and the stage
//! where a malformed task or call is refused.

use std::collections::BTreeMap;

use formula::{Formula, Operation};
use lang::{Args, Label, Loader};
use runtime::task;
use schema::ir::{Argument, Name};
use serde::Serialize;
use serde_json::json;

use super::task::Offer;
use super::{Batch, builder, shrink};

mod execute;
mod formula;
mod reject;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    checked: u64,
    files: BTreeMap<usize, u64>,
    int_min: u64,
    int_max: u64,
    default_text: u64,
    empty_text: u64,
    longest_name: u64,
    operations: BTreeMap<Operation, u64>,
    rejections: BTreeMap<reject::Error, u64>,
    executions: BTreeMap<execute::Case, u64>,
}

#[derive(Clone)]
struct Files(BTreeMap<Label, String>);

impl Loader for Files {
    fn load(&mut self, label: &Label) -> Result<String, String> {
        // A diamond must read each supplied file exactly once.
        self.0
            .remove(label)
            .ok_or_else(|| format!("no source for {label}"))
    }
}

struct Example {
    files: Files,
    entry: Label,
    args: BTreeMap<&'static str, String>,
    agent: String,
    edge: i64,
    text: String,
    flip: bool,
    formula: Formula,
}

impl Example {
    fn draw(seed: u64, call: execute::Case, choices: Option<&[u8]>) -> Self {
        let draw = shrink::bytes(seed, choices);
        let package = format!("tasks/task-{seed:x}");
        let entry = Label::parse(&format!("//{package}/task.star")).unwrap();
        let agent = "a".repeat(1 + usize::from(draw[0] % 64));
        let edge = [i64::MIN, i64::MAX, 0, i64::from(draw[1])][usize::from(draw[2] % 4)];
        let mut args = BTreeMap::from([("edge", format!("{edge:+}"))]);
        let flip = draw[3].is_multiple_of(2);
        if flip || draw[4].is_multiple_of(2) {
            args.insert("flip", flip.to_string());
        }
        let text = match draw[5] % 4 {
            0 => String::from("default"),
            n => {
                let word = ["", "é=🌱", "a\nb\"\\"][usize::from(n - 1)];
                args.insert("text", word.to_owned());
                word.to_owned()
            }
        };
        let mut files = BTreeMap::new();
        files.insert(Label::parse("//options.star").unwrap(), OPTIONS.to_owned());
        let formula = Formula::generate(&draw[6..], flip);
        files.insert(
            Label::parse("//series.star").unwrap(),
            formula.source.clone(),
        );
        let mut module = String::from("//series.star");
        for i in 0..draw[16] % 4 {
            let body = format!("load(\"{module}\", imported = \"series\")\nseries = imported\n");
            module = format!("//relay-{i}.star");
            files.insert(Label::parse(&module).unwrap(), body);
        }
        let bodies = call.source(&module, draw[17].is_multiple_of(2));
        files.insert(Label::parse("//calls.star").unwrap(), bodies);
        let input = format!(
            r#"load("{module}", values = "series")
load("//calls.star", probe = "compute", finish = "judge")
load("//options.star", "WORD")
AGENT = "{agent}"
{ENTRY}"#
        );
        files.insert(entry.clone(), input);
        Self {
            files: Files(files),
            entry,
            args,
            agent,
            edge,
            text,
            flip,
            formula,
        }
    }

    fn args(&self, extra: Option<&str>) -> Result<Args, Vec<String>> {
        let args: Vec<_> = self
            .args
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        Args::parse(args.iter().map(String::as_str).chain(extra))
    }

    fn check(&self, task: &task::Task<Files>, call: execute::Case) {
        assert!(task.files.0.is_empty());
        assert_eq!(task.sources.texts(), &self.files.0);
        let workflow = &task.workflow;
        let agent = workflow.agents().next().unwrap();
        let sandbox = workflow.sandbox(agent.id.role());
        assert_eq!(sandbox.name.as_str(), self.agent);
        assert_eq!(
            workflow.name().as_str(),
            self.entry.path().strip_suffix("/task.star").unwrap()
        );
        assert_eq!(agent.command.argv.args(), [self.text.as_str()]);
        let expected = self.formula.values.as_slice();
        let encoded = serde_json::to_string(expected).unwrap();
        assert_eq!(agent.stdin.as_deref(), Some(encoded.as_str()));
        let (_, job) = workflow.job_functions().next().unwrap();
        assert_eq!(job.body.def.as_str(), "compute");
        assert_eq!(job.keywords["table"], json!({"rows":expected}));
        assert_eq!(job.body.arguments, self.arguments(call));
        assert_eq!(workflow.final_call().keywords["role"], self.agent);
    }

    fn arguments(&self, call: execute::Case) -> BTreeMap<Name, Argument> {
        let edge = (call != execute::Case::MissingArgument).then_some(self.edge);
        BTreeMap::from([
            (Name::from_static("edge"), Argument::Int { default: edge }),
            (
                Name::from_static("flip"),
                Argument::Bool {
                    default: Some(self.flip),
                },
            ),
            (
                Name::from_static("word"),
                Argument::Str {
                    default: Some(self.text.clone()),
                },
            ),
        ])
    }
}

const OPTIONS: &str = r#"EDGE = arg("edge", int)
FLIP = arg("flip", bool, default = False)
TEXT = arg("text", str, default = None)
WORD = "default" if TEXT == None else TEXT
"#;

const ENTRY: &str = r#"
BASE = image("base/Dockerfile")
SOLVER = image("solver/Dockerfile", contexts = {"base": BASE}, args = {"VARIANT": arg("variant", str, default = "primary"), "LABEL": WORD})
JUDGE = image("judge/Dockerfile", mount = {"extra": "//shared"})
TABLE = {"rows": values()}
DEFAULTS = {"user": {"uid": 1, "gid": 1}, "image": SOLVER, "needs": {"cpu_millis": 1000, "memory_bytes": 128 * MiB}}
JOB = {"target": "worker", "body": probe, "keywords": {"table": TABLE}, "calls": 1, "payload_max_bytes": 64 * MiB, "call_timeout_seconds": 30}
workflow(
    name = package_name(),
    deadline_seconds = 120,
    roles = [
        DEFAULTS | {"name": AGENT, "needs": {"cpu_millis": 23000, "memory_bytes": 1 * MiB},
            "runtime": {"agent": {
                "command": {"argv": ("agent", WORD), "cwd": "/"},
                "stdin": json.encode(TABLE["rows"]),
                "grants": [{"name": "sample", "job": JOB}, {"name": "answer", "output": "submit"}],
                "finalize_grace_seconds": 5,
            }}},
        DEFAULTS | {"name": "worker", "runtime": {"target": {"cwd": "/workspace"}}},
        DEFAULTS | {"name": "judge", "image": JUDGE, "runtime": {"target": {"cwd": "/workspace"}}},
    ],
    final = {"target": "judge", "body": finish, "keywords": {"role": AGENT}, "payload_max_bytes": KiB, "timeout_seconds": 30},
)
"#;

fn load(files: Files, entry: &Label, args: &Args) -> Result<task::Task<Files>, lang::Problems> {
    task::load(files, entry, args, |_, recipe, contexts| {
        builder::recipe(recipe, contexts)
    })
    .unwrap()
}

pub(super) fn run(seed: u64, batch: &mut Batch, choices: Option<&[u8]>) {
    let rejection = reject::Error::draw(seed);
    let call = if rejection.is_some() {
        execute::Case::Success
    } else {
        execute::Case::draw(seed / 4)
    };
    shrink::context((rejection, call));
    let mut example = Example::draw(seed, call, choices);
    if let Some(error) = rejection {
        error.boundary(&mut example);
    }
    let args = example.args(None).unwrap();
    batch.record("language", (seed, &example.files.0, &args));
    let loaded = load(example.files.clone(), &example.entry, &args).unwrap();
    example.check(&loaded, call);
    batch.record("checked", loaded.workflow.ir());
    let stats = &mut batch.language;
    stats.checked += 1;
    *stats.files.entry(loaded.sources.texts().len()).or_default() += 1;
    stats.int_min += u64::from(example.edge == i64::MIN);
    stats.int_max += u64::from(example.edge == i64::MAX);
    stats.default_text += u64::from(!example.args.contains_key("text"));
    stats.empty_text += u64::from(example.text.is_empty());
    stats.longest_name += u64::from(example.agent.len() == 64);
    for op in example.formula.operations.iter().copied() {
        *stats.operations.entry(op).or_default() += 1;
    }
    if let Some(error) = rejection {
        error.check(example, batch);
        *batch.language.rejections.entry(error).or_default() += 1;
    } else {
        let (placed, selected) = loaded.place(Offer::local(), offer).unwrap();
        task::capacity(&placed.workflow, &selected, Vec::new(), fits).unwrap();
        call.run(seed, &example, placed, &args, batch);
        *batch.language.executions.entry(call).or_default() += 1;
    }
}

fn offer(model: &Offer) -> placement::Offer<'_> {
    placement::Offer {
        classes: &model.classes,
        policy: model.policy,
    }
}

fn fits(model: &Offer, phases: &[Vec<provider::Role>]) -> Result<(), String> {
    model.capacity.map_or(Ok(()), |check| check(phases))
}
