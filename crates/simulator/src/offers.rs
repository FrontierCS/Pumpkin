//! Two agents lease the same runner. Place their task, then change one
//! demand and check which part of preflight refuses it.

use std::collections::BTreeMap;

use catalog::{A100, Catalog, EPYC, H100};
use containerd_provider::{HOST, Simulated};
use lang::{Args, Label};
use runtime::task;
use schema::ir::{MILLIS_PER_CPU, Name};
use schema::sandbox::MAX_TRANSFER_BYTES;
use schema::workflow::ParseErrors;
use serde::Serialize;

use self::source::Files;
use super::task::Offer;
use super::{Batch, builder, shrink};

mod catalog;
mod source;

#[derive(Default, Serialize)]
pub(super) struct Stats {
    accepted: BTreeMap<&'static str, u64>,
    rejected: BTreeMap<&'static str, u64>,
    reserved_mounts: BTreeMap<&'static str, u64>,
}

#[derive(Debug)]
enum Hardware {
    Generic,
    Flags(Vec<&'static str>),
    Cpu(&'static str),
    Gpu(&'static str, u32),
}

struct Request {
    cpu_millis: u64,
    memory_mib: u64,
    hardware: Hardware,
    companions: u64,
    mount: Option<&'static str>,
    instances: [u32; 2],
    transfer: u64,
    catalog: Catalog,
}

struct Field(&'static str, &'static str);

const NEEDS: Field = Field("/roles/0/needs", "NEEDS = ");
const COMPANIONS: Field = Field("/roles/0/runtime/runner/companions", "COMPANIONS = ");
const MOUNT: Field = Field("/roles/0/assets/1/path", "MOUNT = ");

pub(super) fn run(seed: u64, batch: &mut Batch, choices: Option<&[u8]>) {
    let draw = shrink::bytes(seed, choices);
    let mut request = Request {
        cpu_millis: 125 + u64::from(draw[1]),
        memory_mib: 128 + u64::from(draw[2]),
        hardware: Hardware::Generic,
        companions: 0,
        mount: draw[3].is_multiple_of(2).then_some("/cache-old"),
        instances: [1 + u32::from(draw[4] % 4), 1 + u32::from(draw[5] % 4)],
        transfer: 1 + u64::from(draw[10]),
        catalog: Catalog::Mixed,
    };
    let name = match draw[0] % 4 {
        0 => request.hardware_limits(&draw[6..], batch),
        1 => request.modal(&draw[6..], batch),
        2 => request.features(&draw[6..], batch),
        _ => request.reservation(&draw[6..], batch),
    };
    *batch.offers.rejected.entry(name).or_default() += 1;
}

impl Request {
    fn hardware_limits(&mut self, draw: &[u8], batch: &mut Batch) -> &'static str {
        let first = draw[1].is_multiple_of(2);
        let (name, why) = match draw[0] % 5 {
            0 => {
                self.cpu_millis = 4 * MILLIS_PER_CPU;
                self.memory_mib = 3 * 1024;
                self.hardware = Hardware::Flags(vec!["avx2"]);
                self.accept("ec2/vector", batch);
                if first {
                    self.cpu_millis += 1;
                    let errors = self.unplaced(NEEDS, "`ec2/vector`: 4 CPUs", batch);
                    // Both classes are short on CPU. The larger memory of wide
                    // doesn't justify lowering a CPU request further.
                    let advice = "lower the role's `cpu_millis` to 4000, which `ec2/vector` offers";
                    let help = &errors.as_slice()[0].help;
                    assert!(help.iter().any(|line| line == advice), "{errors}");
                    return "cpu";
                }
                self.memory_mib += 1;
                ("memory", "`ec2/vector`: 3.0 GiB".to_owned())
            }
            1 => {
                let (flag, site) = if first {
                    ("sse4_2", "ec2/vector")
                } else {
                    self.memory_mib += 3 * 1024;
                    ("avx2", "ec2/wide")
                };
                self.hardware = Hardware::Flags(vec![flag, flag]);
                self.accept(site, batch);
                self.hardware = Hardware::Flags(vec![flag, flag, "amx_tile"]);
                ("flags", format!("`{site}`: without `amx_tile`"))
            }
            2 => {
                self.hardware = Hardware::Cpu(EPYC);
                self.accept("ec2/zen", batch);
                self.hardware = Hardware::Cpu("AMD EPYC 7R32 Processor");
                ("cpu_model", format!("`ec2/zen`: CPU `{EPYC}`"))
            }
            family => {
                let (model, count, class) = if family == 3 {
                    (H100, 2, "modal/h100")
                } else {
                    (A100, 1, "modal/a100")
                };
                // GPU classes can accept a request below the CPU-only minimum.
                self.cpu_millis = 124;
                self.companions = u64::from(draw[2] % 4);
                self.hardware = Hardware::Gpu(model, count);
                self.accept(class, batch);
                let name = if first {
                    self.hardware = Hardware::Gpu("NVIDIA L4", count);
                    "gpu_model"
                } else if count > 1 && !draw[3].is_multiple_of(2) {
                    self.hardware = Hardware::Gpu(model, count - 1);
                    "gpu_surplus"
                } else {
                    self.hardware = Hardware::Gpu(model, count + 1);
                    "gpu_count"
                };
                (name, format!("`{class}`: {count} × `{model}`"))
            }
        };
        shrink::context(name);
        self.unplaced(NEEDS, &why, batch);
        name
    }

    fn modal(&mut self, draw: &[u8], batch: &mut Batch) -> &'static str {
        let high = draw[1].is_multiple_of(2);
        let peers = u64::from(draw[2] % 4);
        let class = |large| if large { "modal/large" } else { "modal/cpu" };
        if draw[0].is_multiple_of(3) {
            const MAX_COMPANIONS: u64 = 250;
            const CPU_MILLIS_PER_COMPANION: u64 = 32;
            const MIB_PER_COMPANION: u64 = 32;
            // Leave slack in two limits and put the third exactly at capacity.
            let cap = draw[3].is_multiple_of(8);
            let held = if cap { MAX_COMPANIONS } else { 4 + peers };
            self.companions = held;
            self.cpu_millis = CPU_MILLIS_PER_COMPANION * (held + u64::from(cap || !high));
            self.memory_mib = MIB_PER_COMPANION * (held + u64::from(cap || high));
            self.accept(class(cap), batch);
            self.companions += 1;
            let limit = if cap {
                format!("at most {MAX_COMPANIONS}")
            } else {
                held.to_string()
            };
            let why = format!("`{}`: a Modal sandbox holds {limit} companions", class(cap));
            self.unplaced(COMPANIONS, &why, batch);
            return "companion_limit";
        }
        self.catalog = Catalog::Modal;
        self.companions = peers;
        let outside = |n: u64| if high { n + 1 } else { n - 1 };
        let name = if draw[0].is_multiple_of(2) {
            self.cpu_millis = if high { 64_000 } else { 125 };
            self.accept(class(high), batch);
            self.cpu_millis = outside(self.cpu_millis);
            "modal_cpu"
        } else {
            self.memory_mib = if high { 336 * 1024 } else { 128 };
            self.accept(class(high), batch);
            self.memory_mib = outside(self.memory_mib);
            "modal_memory"
        };
        let why = format!("`{}`: Modal CPU-only sandboxes require", class(high));
        shrink::context(name);
        self.unplaced(NEEDS, &why, batch);
        name
    }

    fn features(&mut self, draw: &[u8], batch: &mut Batch) -> &'static str {
        match draw[0] % 5 {
            0 => {
                self.catalog = Catalog::Ec2;
                self.accept(self.catalog.standard(), batch);
                self.companions = 1 + u64::from(draw[1] % 4);
                self.unplaced(COMPANIONS, "`ec2/cpu`: holds no companions", batch);
                "companions"
            }
            1 => {
                self.catalog = Catalog::Compute;
                self.mount = None;
                self.accept(self.catalog.standard(), batch);
                self.mount = Some("/models");
                let assets = Field("/roles/0/assets", "ASSETS = ");
                self.unplaced(assets, "`sim/compute`: holds no assets", batch);
                "assets"
            }
            2 => {
                self.mount = Some("/cache-old");
                self.accept(self.catalog.standard(), batch);
                self.mount = Some("/cache/models");
                self.invalid(MOUNT, "is below `/cache`", batch);
                "overlap"
            }
            3 => {
                self.catalog = Catalog::Local;
                self.accept(self.catalog.standard(), batch);
                if draw[1].is_multiple_of(2) {
                    self.hardware = Hardware::Flags(vec!["avx2"]);
                    self.unplaced(NEEDS, "`sim/container`: without `avx2`", batch);
                    "host_flags"
                } else {
                    self.hardware = Hardware::Gpu(H100, 1);
                    self.unplaced(NEEDS, "`sim/container`: no GPU", batch);
                    "host_gpu"
                }
            }
            _ => {
                let paths = [
                    (Catalog::Local, "/tmp/models", "/tmp"),
                    (Catalog::Ec2, "/etc/hosts-old", "/etc/hosts"),
                    (Catalog::Ec2, "/etc/config", "/etc/resolv.conf/db"),
                    (Catalog::Modal, "/__modal-old", "/__modal"),
                    (Catalog::Modal, "/__modal2", "/__modal/models"),
                ];
                let (site, valid, reserved) = paths[usize::from(draw[3]) % paths.len()];
                self.catalog = site;
                self.mount = Some(valid);
                self.accept(site.standard(), batch);
                self.mount = Some(reserved);
                let why = format!("`{}`: holds no asset at `{reserved}`", site.standard());
                self.unplaced(MOUNT, &why, batch);
                *batch.offers.reserved_mounts.entry(reserved).or_default() += 1;
                "mount"
            }
        }
    }

    fn reservation(&mut self, draw: &[u8], batch: &mut Batch) -> &'static str {
        match draw[0] % 4 {
            0 => {
                self.transfer = MAX_TRANSFER_BYTES;
                self.accept(self.catalog.standard(), batch);
                self.transfer += 1;
                let limit = Field(
                    "/roles/1/runtime/agent/grants/0/session/transfer_bytes",
                    "LIMIT = ",
                );
                self.invalid(limit, "over the transfer limit", batch);
                "transfer"
            }
            1 => {
                self.instances[0] = u32::MAX - self.instances[1];
                self.accept(self.catalog.standard(), batch);
                self.instances[0] += 1;
                self.invalid(
                    Field("/roles/0", "RUNNER = "),
                    "simultaneous sandboxes",
                    batch,
                );
                "instances"
            }
            2 => {
                self.catalog = Catalog::Local;
                let cores = Simulated::class().offers.cpu_millis.get() / MILLIS_PER_CPU;
                let instances = self.instances.iter().sum::<u32>();
                // Each agent holds a whole core. The final judge reuses a core.
                self.cpu_millis = (cores - 2) / u64::from(instances) * MILLIS_PER_CPU;
                self.accept(self.catalog.standard(), batch);
                self.cpu_millis += 1;
                self.too_large(batch);
                "cores"
            }
            _ => {
                self.accept(self.catalog.standard(), batch);
                self.empty(batch);
                "empty"
            }
        }
    }
}

fn location(source: &str, marker: &str) -> String {
    let line = source
        .lines()
        .position(|line| line.starts_with(marker))
        .unwrap();
    format!("offers.star:{}:{}", line + 1, marker.len() + 1)
}

impl Request {
    fn accept(&self, runner: &'static str, batch: &mut Batch) {
        shrink::context((runner, &self.hardware));
        self.capacity(&self.source(), runner, batch).unwrap();
        *batch.offers.accepted.entry(runner).or_default() += 1;
    }

    fn invalid(&self, Field(at, marker): Field, why: &str, batch: &mut Batch) {
        let source = self.source();
        shrink::context((at, why, self.mount));
        let problems = load(&source, batch).err().unwrap();
        let report = problems.to_string();
        assert_eq!(problems.count(), 1, "{report}");
        let first = report.lines().next().unwrap();
        let prefix = format!("{}: ", location(&source, marker));
        assert!(
            first.starts_with(&prefix) && first.contains(why),
            "{report}"
        );
        let pointer = format!("the IR's {at}");
        assert!(
            report.lines().any(|line| line.trim() == pointer),
            "{report}"
        );
        batch.record("offer-schema", report);
    }

    fn unplaced(&self, Field(at, marker): Field, why: &str, batch: &mut Batch) -> ParseErrors {
        let source = self.source();
        shrink::context((at, why, &self.hardware, self.mount));
        let loaded = load(&source, batch).unwrap();
        let host = matches!(self.catalog, Catalog::Local)
            .then(|| HOST.check(&loaded.workflow, &Name::from_static("sim")));
        let task::Misplaced { errors, source_map } =
            loaded.place(self.catalog.offers(), offering).err().unwrap();
        if let Some(preflight) = host {
            // The host knows about GPUs and reserved mounts before it measures CPU flags.
            if matches!(self.hardware, Hardware::Flags(_)) {
                preflight.unwrap();
            } else {
                assert_eq!(preflight.unwrap_err(), errors);
            }
        }
        let errors = errors.in_source(|at| source_map.place(at));
        assert_eq!(errors.as_slice().len(), 1, "{errors}");
        let error = &errors.as_slice()[0];
        assert_eq!(error.at.ir.as_str(), at, "{error}");
        assert_eq!(error.at.source, Some(location(&source, marker)), "{error}");
        assert!(
            error.why.iter().any(|reason| reason.starts_with(why)),
            "{error}"
        );
        batch.record("offer-placement", error.to_string());
        errors
    }

    fn empty(&self, batch: &mut Batch) {
        let source = self.source();
        let loaded = load(&source, batch).unwrap();
        shrink::context("empty");
        let task::Misplaced { errors, source_map } =
            loaded.place(BTreeMap::new(), offering).err().unwrap();
        let errors = errors.in_source(|at| source_map.place(at));
        assert_eq!(errors.as_slice().len(), 4);
        for (i, error) in errors.as_slice().iter().enumerate() {
            assert_eq!(error.at.ir.as_str(), format!("/roles/{i}/needs"));
            let marker = if i == 0 { "NEEDS = " } else { "SMALL = " };
            assert_eq!(error.at.source, Some(location(&source, marker)));
            assert_eq!(error.why, ["no class is offered"]);
        }
        batch.record("offer-placement", errors.to_string());
    }

    fn too_large(&self, batch: &mut Batch) {
        let source = self.source();
        shrink::context("cores");
        let errors = self
            .capacity(&source, self.catalog.standard(), batch)
            .unwrap_err();
        assert_eq!(errors.as_slice().len(), 1, "{errors}");
        let error = &errors.as_slice()[0];
        assert_eq!(error.at.ir.as_str(), "/roles");
        assert_eq!(error.at.source, Some(location(&source, "ROLES = ")));
        let runners = self.instances.iter().sum::<u32>();
        let reason = "provider `sim`: the roles that run at once need more whole cores";
        assert!(error.message.starts_with(reason), "{error}");
        assert!(
            error.message.contains(&format!("for each of {runners}")),
            "{error}"
        );
        batch.record("offer-capacity", error.to_string());
    }

    fn capacity(&self, source: &str, runner: &str, batch: &mut Batch) -> Result<(), ParseErrors> {
        let loaded = load(source, batch).unwrap();
        if matches!(self.catalog, Catalog::Local) {
            HOST.check(&loaded.workflow, &Name::from_static("sim"))
                .unwrap();
        }
        let (task, selected) = loaded.place(self.catalog.offers(), offering).unwrap();
        let placed = &task.workflow;
        let workflow = placed.workflow();
        let runners = self.instances.iter().sum::<u32>();
        let work = [("lab", runners), ("left", 1), ("right", 1)];
        let judge = [("judge", 1)];
        let small = self.catalog.standard();
        let roles = [
            (runner, 0, work[0]),
            (small, 0, work[1]),
            (small, 0, work[2]),
            (small, 1, judge[0]),
        ];
        let mut assignments = BTreeMap::<_, [Vec<_>; 2]>::new();
        for ((role, sandbox), (expected, phase, binding)) in workflow.roles().zip(roles) {
            let placement = placed.placement(role);
            let actual = format!("{}/{}", placement.provider, placement.class);
            assert_eq!(actual, expected, "{}", sandbox.name);
            let class = &selected.get(&placement.provider).classes[&placement.class];
            assert_eq!(placement.startup.as_secs(), class.startup_seconds.get());
            assignments.entry(&placement.provider).or_default()[phase].push(binding);
            batch.record("offer-selected", (&sandbox.name, actual, placement.startup));
        }
        assert!(
            selected
                .iter()
                .map(|(name, _)| name)
                .eq(assignments.keys().copied())
        );
        let counts = workflow.capacity().phases().map(|phase| {
            phase
                .iter()
                .map(|(&id, n)| (workflow.sandbox(id).name.as_str(), n.get()))
                .collect::<Vec<_>>()
        });
        assert_eq!(counts[0], work);
        assert_eq!(counts[1], judge);
        batch.record("offer-instances", counts);
        let result = task::capacity(placed, &selected, vec![], |offer, phases| {
            let (provider, expected) = assignments.pop_first().unwrap();
            assert!(std::ptr::eq(offer, selected.get(provider)));
            let actual = self.bindings(phases);
            let active = expected.iter().filter(|phase| !phase.is_empty());
            assert!(active.eq(&actual), "{provider}: {expected:?} vs {actual:?}");
            batch.record("offer-capacity-phases", (provider, actual));
            offer.capacity.map_or(Ok(()), |check| check(phases))
        });
        assert!(assignments.is_empty());
        result.map_err(|errors| errors.in_source(|at| task.source_map.place(at)))
    }

    fn bindings<'a>(&self, phases: &'a [Vec<provider::Role>]) -> Vec<Vec<(&'a str, u32)>> {
        let binding = |role: &'a provider::Role| {
            let (cpu, mib, companions) = if role.name == Name::from_static("lab") {
                (self.cpu_millis, self.memory_mib, self.companions)
            } else {
                (125, 128, 0)
            };
            assert_eq!((role.user.uid.get(), role.user.gid.get()), (1, 1));
            assert_eq!(role.resources.cpu_millis.get(), cpu);
            assert_eq!(role.resources.memory_bytes.mib(), mib);
            assert_eq!(role.companions as u64, companions);
            (role.name.as_str(), role.instances.get())
        };
        phases
            .iter()
            .map(|phase| phase.iter().map(binding).collect())
            .collect()
    }
}

fn offering(offer: &Offer) -> placement::Offer<'_> {
    placement::Offer {
        classes: &offer.classes,
        policy: offer.policy,
    }
}

fn load<'a>(source: &'a str, batch: &mut Batch) -> Result<task::Task<Files<'a>>, lang::Problems> {
    batch.record("offer-request", source);
    let entry = Label::parse("//offers.star").unwrap();
    let args = Args::parse([]).unwrap();
    task::load(Files(source), &entry, &args, |_, recipe, contexts| {
        builder::recipe(recipe, contexts)
    })
    .unwrap()
}
