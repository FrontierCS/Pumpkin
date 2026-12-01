//! Explain hardware mismatches and suggest changes that would place the role.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use schema::ir::{CpuFlag, CpuModel, Gpu, MILLIS_PER_CPU};
use schema::words;
use schema::workflow::{MemoryBytes, Needs, Sandbox};

use crate::{Classes, Facts, Rejected};

pub(super) enum Need {
    Cpu(NonZeroU64),
    Memory(NonZeroU64),
    Gpu(Option<Gpu>),
    CpuFeatures(Vec<CpuFlag>),
    CpuModel(Option<CpuModel>),
}

pub(super) fn unmet(needs: &Needs, facts: Facts<'_>) -> Vec<Need> {
    let (measured, gpu, cpu_model) = match facts {
        Facts::Declared(offers) => (Some(offers), &offers.gpu, &offers.cpu_model),
        Facts::Unmeasured(host) => (None, &host.gpu, &host.cpu_model),
    };
    let mut missing = Vec::new();
    if let Some(offers) = measured {
        if offers.cpu_millis < needs.cpu_millis {
            missing.push(Need::Cpu(offers.cpu_millis));
        }
        if offers.memory_bytes.get() < needs.memory_bytes.get() {
            missing.push(Need::Memory(offers.memory_bytes));
        }
    }
    if &needs.gpu != gpu {
        missing.push(Need::Gpu(gpu.clone()));
    }
    if let Some(offers) = measured {
        let missing_flags: Vec<_> = needs
            .cpu_features
            .difference(&offers.cpu_features)
            .cloned()
            .collect();
        if !missing_flags.is_empty() {
            missing.push(Need::CpuFeatures(missing_flags));
        }
    }
    if &needs.cpu_model != cpu_model {
        missing.push(Need::CpuModel(cpu_model.clone()));
    }
    missing
}

impl Need {
    pub(super) fn offered(&self, needs: &Needs) -> String {
        match self {
            Self::Cpu(cpu) => cpus(*cpu),
            Self::Memory(bytes) => words::exact_size(bytes.get()),
            Self::Gpu(None) => "no GPU".to_owned(),
            Self::Gpu(Some(gpu)) if needs.gpu.is_none() => {
                format!("{} (only for roles that need it)", gpus(gpu))
            }
            Self::Gpu(Some(gpu)) => gpus(gpu),
            Self::CpuModel(None) => "no stated CPU model".to_owned(),
            Self::CpuModel(Some(model)) if needs.cpu_model.is_none() => {
                format!("CPU `{model}` (only for roles that need it)")
            }
            Self::CpuModel(Some(model)) => format!("CPU `{model}`"),
            Self::CpuFeatures(missing) => format!("without {}", flags(missing)),
        }
    }
}

pub(super) fn changes(
    sandbox: &Sandbox,
    companions: usize,
    rejected: &[Rejected<'_>],
) -> Vec<String> {
    let mut changes = Vec::new();
    // For each set of fields to lower, keep the most CPU, then the most memory.
    let mut reductions = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for r in rejected {
        if !r.features.is_empty() {
            continue;
        }
        // A smaller request can leave too few resources for the role's companions.
        let fits_companions =
            |adjusted: &Needs| r.candidate.policy.holds_companions(adjusted, companions);
        let class = r.candidate.name();
        let (cpu, memory) = match r.unmet.as_slice() {
            [Need::Cpu(cpu)] => (Some(*cpu), None),
            [Need::Memory(bytes)] => (None, Some(*bytes)),
            [Need::Cpu(cpu), Need::Memory(bytes)] => (Some(*cpu), Some(*bytes)),
            other => {
                if let Some((adjusted, hardware, change)) =
                    alternative(&sandbox.needs, other, &class)
                    && fits_companions(&adjusted)
                    && seen.insert(hardware)
                {
                    changes.push(change);
                }
                continue;
            }
        };
        if let Classes::Fixed(change) = r.candidate.policy.classes
            && !changes.iter().any(|c| c == change)
        {
            changes.push(change.to_owned());
        }
        let Some((adjusted, fields)) = reduction(&sandbox.needs, cpu, memory) else {
            continue;
        };
        if !fits_companions(&adjusted) {
            continue;
        }
        let size = (adjusted.cpu_millis, adjusted.memory_bytes.get());
        let category = (memory.is_some(), cpu.is_none());
        if reductions
            .get(&category)
            .is_none_or(|(most, _)| *most < size)
        {
            let message = format!("lower the role's {fields}, which {class} offers");
            reductions.insert(category, (size, message));
        }
    }
    changes.extend(reductions.into_values().map(|(_, help)| help));
    changes
}

/// Suggest a different GPU or CPU model only if the role already asks for one.
fn alternative(needs: &Needs, unmet: &[Need], class: &str) -> Option<(Needs, String, String)> {
    let mut adjusted = needs.clone();
    let (hardware, help) = match unmet {
        [Need::Gpu(Some(gpu))] if needs.gpu.is_some() => {
            adjusted.gpu = Some(gpu.clone());
            let hardware = gpus(gpu);
            let help = format!("change the role's `gpu` to {hardware}, which {class} has");
            (hardware, help)
        }
        [Need::CpuModel(Some(model))] if needs.cpu_model.is_some() => {
            adjusted.cpu_model = Some(model.clone());
            (
                model.to_string(),
                format!("change the role's `cpu_model` to `{model}`, which {class} states"),
            )
        }
        _ => return None,
    };
    Some((adjusted, hardware, help))
}

fn reduction(
    needs: &Needs,
    cpu: Option<NonZeroU64>,
    memory: Option<NonZeroU64>,
) -> Option<(Needs, String)> {
    let mut adjusted = needs.clone();
    let mut fields = Vec::new();
    if let Some(cpu) = cpu {
        adjusted.cpu_millis = cpu;
        fields.push(format!("`cpu_millis` to {cpu}"));
    }
    if let Some(bytes) = memory {
        let limit = MemoryBytes::floor(bytes)?;
        adjusted.memory_bytes = limit;
        fields.push(format!(
            "`memory_bytes` to {} ({})",
            limit.get(),
            words::exact_size(limit.get())
        ));
    }
    Some((adjusted, fields.join(" and ")))
}

pub(super) fn stated(needs: &Needs) -> String {
    let Needs {
        cpu_millis,
        memory_bytes,
        gpu,
        cpu_features,
        cpu_model,
    } = needs;
    let mut stated = Vec::from([cpus(*cpu_millis), words::exact_size(memory_bytes.get())]);
    stated.extend(gpu.as_ref().map(gpus));
    if !cpu_features.is_empty() {
        stated.push(format!("the CPU flags {}", flags(cpu_features)));
    }
    stated.extend(cpu_model.as_ref().map(|model| format!("CPU `{model}`")));
    stated.join(", ")
}

pub(super) fn wanted(needs: &Needs) -> String {
    let Needs {
        cpu_millis,
        memory_bytes,
        gpu,
        cpu_features,
        cpu_model,
    } = needs;
    let mut exact: Vec<String> = gpu.iter().map(gpus).collect();
    if !cpu_features.is_empty() {
        exact.push(format!("the CPU flags {}", flags(cpu_features)));
    }
    exact.extend(cpu_model.iter().map(|model| format!("CPU `{model}`")));
    let least = format!(
        "at least {} and {}",
        cpus(*cpu_millis),
        words::exact_size(memory_bytes.get())
    );
    if exact.is_empty() {
        least
    } else {
        format!("{}, and {least}", exact.join(", "))
    }
}

fn cpus(millis: NonZeroU64) -> String {
    let (whole, thousandths) = (millis.get() / MILLIS_PER_CPU, millis.get() % MILLIS_PER_CPU);
    if thousandths == 0 {
        return words::counted(whole, "CPU");
    }
    let fraction = format!("{thousandths:03}");
    format!("{whole}.{} CPUs", fraction.trim_end_matches('0'))
}

fn gpus(gpu: &Gpu) -> String {
    let Gpu { count, model } = gpu;
    format!("{count} × `{model}`")
}

fn flags<'f>(flags: impl IntoIterator<Item = &'f CpuFlag>) -> String {
    let flags: Vec<String> = flags.into_iter().map(|flag| format!("`{flag}`")).collect();
    flags.join(", ")
}
