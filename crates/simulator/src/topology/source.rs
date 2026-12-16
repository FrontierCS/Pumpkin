use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroUsize;

use lang::{Args, Bounds, Label, Loader};
use runtime::{AgentWork, SessionCommand, SimulationCall, task as bodies};
use schema::ir::{Argv, Name, OutputMode};

use super::{Batch, Draw, Graph, Output, Platform, task};
use crate::builder;

struct Files(String);

pub(super) struct Inputs {
    pub outputs: Vec<Vec<SimulationCall>>,
    pub agents: BTreeMap<Name, AgentWork>,
}

impl Loader for Files {
    fn load(&mut self, file: &Label) -> Result<String, String> {
        if file == &Label::parse("//tasks/entry.star")? {
            return Ok(std::mem::take(&mut self.0));
        }
        assert_eq!(file, &Label::parse("//calls.star")?);
        Ok(include_str!("calls.star").to_owned())
    }
}

const IMPORTS: &str = r#"load("//calls.star", "agent", "job", "judge", "output", "role", "runner", "session", "target")
I0 = image("root/Dockerfile")
"#;

fn images(draw: &mut Draw, nodes: usize, branches: usize, stats: &mut super::Stats) -> String {
    let mut source = IMPORTS.to_owned();
    let mut tips = Vec::new();
    for n in 1..nodes {
        let args = format!(r#"args = {{"VARIANT": "layer-{n}"}}"#);
        if n > branches && tips.len() > 1 && (nodes - n == tips.len() - 1 || draw.below(3) == 0) {
            let left = tips.swap_remove(draw.below(tips.len()));
            let right = tips.swap_remove(draw.below(tips.len()));
            writeln!(source, r#"I{n} = image("merge/Dockerfile", contexts = {{"left": I{left}, "right": I{right}}}, {args})"#).unwrap();
            stats.merges += 1;
        } else {
            let prior = if n <= branches {
                0
            } else {
                tips.swap_remove(draw.below(tips.len()))
            };
            writeln!(
                source,
                r#"I{n} = image("solver/Dockerfile", contexts = {{"base": I{prior}}}, {args})"#
            )
            .unwrap();
        }
        tips.push(n);
    }
    assert_eq!(tips, [nodes - 1]);
    stats.images += nodes as u64;
    source
}

impl Graph {
    fn grants(&self, index: usize) -> String {
        let agent = &self.agents[index];
        let mut grants = Vec::new();
        for (i, grant) in agent.grants.iter().enumerate() {
            let n = grant.target;
            let target = &self.targets[n];
            let shared = if target.shared { "True" } else { "False" };
            let member = target
                .lease
                .map(|j| self.runners[j].member())
                .unwrap_or_default();
            grants.push(format!(
                r#"job("ask{i}", "site{n}", {shared}, {}, "{member}")"#,
                grant.calls
            ));
        }
        if let Some(id) = agent.lease {
            grants.push(format!(r#"session("direct", "room{id}", 1)"#));
        }
        for (mode, _) in agent.output.modes() {
            grants.push(format!(r#"output("{mode}")"#));
        }
        grants.join(", ")
    }

    fn source(&self, draw: &mut Draw, nodes: usize, branches: usize, batch: &mut Batch) -> String {
        let mut source = images(draw, nodes, branches, &mut batch.topology);
        let mut roles = Vec::new();
        let last = nodes - 1;
        let mut role = |name: String, image, runtime: String, large: bool| {
            let cpu = [125, 250, 500, 1000][draw.below(4)];
            let memory = if large {
                2048
            } else {
                [128, 256, 512, 1024][draw.below(4)]
            };
            roles.push(format!(
                r#"role("{name}", I{image}, {cpu}, {memory}, {runtime})"#
            ));
        };
        for i in 0..self.agents.len() {
            let grants = self.grants(i);
            role(
                format!("member{i}"),
                0,
                format!("agent([{grants}], 5)"),
                false,
            );
        }
        for (i, site) in self.targets.iter().enumerate() {
            let lifetime = if site.shared {
                "work_phase"
            } else {
                "per_call"
            };
            let sessions = site
                .lease
                .map(|j| format!(r#"session("bridge", "room{j}", 3)"#))
                .unwrap_or_default();
            let runtime = format!(r#"target("{lifetime}", [{sessions}])"#);
            role(format!("site{i}"), last, runtime, i % 2 == 1);
        }
        for (i, runner) in self.runners.iter().enumerate() {
            let peers: Vec<_> = (1..=runner.companions)
                .map(|n| format!("peer-{n}"))
                .collect();
            role(
                format!("room{i}"),
                0,
                format!("runner({peers:?}, I0)"),
                false,
            );
        }
        role(
            "judge".into(),
            last,
            r#"target("per_call", [])"#.into(),
            self.platform == Platform::Mixed,
        );
        draw.shuffle(&mut roles);
        writeln!(
            source,
            r#"workflow(
    name = "group/joint",
    deadline_seconds = 300,
    roles = [{}],
    final = {{"target": "judge", "body": judge, "payload_max_bytes": 8192, "timeout_seconds": 60}},
)"#,
            roles.join(",\n        ")
        )
        .unwrap();
        source
    }

    pub(super) fn build(&self, draw: &mut Draw, args: &Args, batch: &mut Batch) -> task::Task {
        let nodes = 2 + draw.below(6);
        let branches = 1 + draw.below(nodes / 2);
        let source = self.source(draw, nodes, branches, batch);
        let entry = Label::parse("//tasks/entry.star").unwrap();
        let loaded = bodies::load(Files(source), &entry, args, |_, recipe, contexts| {
            builder::recipe(recipe, contexts)
        })
        .unwrap()
        .unwrap();
        batch.record("topology-source", loaded.sources.texts());
        let (placed, selected) = loaded
            .place(self.offers(), |o| placement::Offer {
                classes: &o.classes,
                policy: o.policy,
            })
            .unwrap();
        bodies::capacity(&placed.workflow, &selected, Vec::new(), |o, phases| {
            o.capacity.map_or(Ok(()), |fits| fits(phases))
        })
        .unwrap();
        let repeat = lang::evaluate(&entry, &mut &placed.sources, args, Bounds::WORKFLOW).unwrap();
        let width = NonZeroUsize::new(1 + draw.below(4)).unwrap();
        let built = builder::graph(placed.workflow, placed.plan, repeat, width, nodes);
        let mut running = 0_usize;
        let mut peak = 0;
        for observation in &built.trace {
            match observation.event {
                builder::Event::Started => {
                    running += 1;
                    peak = peak.max(running);
                }
                builder::Event::Published => running -= 1,
                _ => {}
            }
        }
        assert_eq!(running, 0);
        assert_eq!(peak, branches.min(width.get()));
        batch.topology.parallel_builds += u64::from(peak > 1);
        batch.record(
            "topology-build",
            (&built.trace, built.placed.workflow().ir()),
        );
        task::Task {
            placed: built.placed,
            sources: placed.sources,
            builds: built.trace,
            store: built.store,
        }
    }

    pub(super) fn script(&self, task: &task::Task) -> Inputs {
        let workflow = task.placed.workflow();
        let ordinal: BTreeMap<_, _> = workflow
            .agents()
            .enumerate()
            .map(|(i, agent)| (&workflow.sandbox(agent.id.role()).name, i))
            .collect();
        let mut agents = BTreeMap::new();
        let mut outputs = vec![Vec::new(); self.agents.len()];
        for (i, agent) in self.agents.iter().enumerate() {
            let name: Name = format!("member{i}").try_into().unwrap();
            let mut work = AgentWork::default();
            for (job, grant) in agent.grants.iter().enumerate() {
                for step in 0..grant.calls {
                    let mut arguments = BTreeMap::from([
                        (Name::from_static("step"), format!("{step:+}")),
                        (Name::from_static("key"), format!("k{job}")),
                    ]);
                    if step != 0 {
                        arguments.insert(Name::from_static("flip"), "true".to_owned());
                    }
                    work.jobs.push(SimulationCall {
                        grant: format!("ask{job}").try_into().unwrap(),
                        arguments,
                        payload: format!("{name}/ask{job}/{step} 🌱\n").into_bytes(),
                    });
                }
            }
            if let Some(id) = agent.lease {
                work.session = Some(SessionCommand {
                    grant: Name::from_static("direct"),
                    container: self.runners[id].member().try_into().unwrap(),
                    argv: Argv::try_from(vec!["cat".to_owned()]).unwrap(),
                });
            }
            outputs[ordinal[&name]] = agent.output.calls(&name);
            agents.insert(name, work);
        }
        Inputs { outputs, agents }
    }
}

impl Output {
    pub(super) fn modes(self) -> &'static [(&'static str, OutputMode)] {
        use OutputMode::{Finish, Save, Submit};
        match self {
            Self::Absent => &[],
            Self::Submit | Self::Empty => &[("submit", Submit)],
            Self::Save => &[("save", Save)],
            Self::Finish => &[("finish", Finish)],
            Self::SaveFinish => &[("save", Save), ("finish", Finish)],
        }
    }

    fn calls(self, name: &Name) -> Vec<SimulationCall> {
        let writes = || format!("answer={name}\n").into_bytes();
        let save = || SimulationCall {
            grant: Name::from_static("save"),
            arguments: BTreeMap::new(),
            payload: writes(),
        };
        let finish = || SimulationCall {
            grant: Name::from_static("finish"),
            arguments: BTreeMap::new(),
            payload: Vec::new(),
        };
        let submit = |bytes| SimulationCall::submit(Name::from_static("submit"), bytes, true);
        match self {
            Self::Absent => Vec::new(),
            Self::Empty => vec![submit(Vec::new())],
            Self::Submit => vec![submit(writes())],
            Self::Save => vec![save()],
            Self::Finish => vec![finish()],
            Self::SaveFinish => vec![save(), finish()],
        }
    }
}
