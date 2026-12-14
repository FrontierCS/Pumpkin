use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use provider::{Role, RunTag};
use schema::ir::{MILLIS_PER_CPU, Name};
use schema::workflow::Resources;
use serde::{Deserialize, Serialize};

pub(super) type Shares = BTreeMap<String, CpuList>;

/// Linux CPU list syntax (e.g. `0-3,8`); non-empty when deserialized.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct CpuList(pub(super) BTreeSet<u32>);

impl TryFrom<String> for CpuList {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let cpus = Self::parse(&text)?;
        if cpus.0.is_empty() {
            return Err("the CPU list is empty: name one CPU at least, such as `0`".to_owned());
        }
        Ok(cpus)
    }
}

impl CpuList {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut cpus = BTreeSet::new();
        let unread = |text: &str| format!("`{text}` is no CPU list: expected one such as `0-3,8`");
        for part in text.trim().split(',').filter(|part| !part.is_empty()) {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let (Ok(first), Ok(last)) = (first.parse::<u32>(), last.parse::<u32>()) else {
                return Err(unread(text.trim()));
            };
            if first > last {
                return Err(unread(text.trim()));
            }
            cpus.extend(first..=last);
        }
        Ok(Self(cpus))
    }
}

impl Serialize for CpuList {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl fmt::Display for CpuList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut cpus = self.0.iter().copied().peekable();
        let mut first = true;
        while let Some(start) = cpus.next() {
            let mut end = start;
            while cpus
                .next_if(|&next| Some(next) == end.checked_add(1))
                .is_some()
            {
                end += 1;
            }
            let comma = if first { "" } else { "," };
            first = false;
            if end == start {
                write!(f, "{comma}{start}")?;
            } else {
                write!(f, "{comma}{start}-{end}")?;
            }
        }
        Ok(())
    }
}

// Assigns disjoint whole cores within each phase (reusing across non-overlapping phases) and
// returns the peak core count.
pub(super) fn lay_out(cores: &[&Vec<u32>], phases: &[Vec<Role>]) -> Option<(Shares, usize)> {
    let mut shares = Shares::new();
    let mut taken = 0;
    for phase in phases {
        let mut at = 0;
        for Role {
            name,
            resources,
            instances,
            ..
        } in phase
        {
            for instance in 0..instances.get() {
                let mut share = CpuList::default();
                while u64::try_from(share.0.len()).unwrap_or(u64::MAX) < of_role(resources) {
                    share.0.extend(cores.get(at)?.iter());
                    at += 1;
                }
                let key = instance_key(name, instance);
                assert!(
                    shares.insert(key.clone(), share).is_none(),
                    "instance `{key}` is named twice"
                );
            }
        }
        taken = taken.max(at);
    }
    Some((shares, taken))
}

fn instance_key(role: &Name, instance: u32) -> String {
    format!("{role}/{instance}")
}

fn of_role(resources: &Resources) -> u64 {
    resources.cpu_millis.get().div_ceil(MILLIS_PER_CPU)
}

pub(super) fn capacity(
    cores: &[Vec<u32>],
    phases: &[Vec<Role>],
) -> Result<(Shares, usize), String> {
    let all: Vec<&Vec<u32>> = cores.iter().collect();
    let Some(layout) = lay_out(&all, phases) else {
        let cpus_count: usize = cores.iter().map(Vec::len).sum();
        return Err(format!(
            "the roles that run at once need more whole cores than the {} that sandboxes get, \
             {cpus_count} CPUs in all, as each sandbox holds whole cores for its CPUs ({}): \
             change their needs, or run it where sandboxes are larger",
            all.len(),
            needs(phases)
        ));
    };
    Ok(layout)
}

pub(super) fn needs(phases: &[Vec<Role>]) -> String {
    let needs: Vec<String> = (phases.iter().flatten())
        .map(|role| {
            let (cpus, instances) = (of_role(&role.resources), role.instances);
            match instances.get() {
                1 => format!("`{}` {cpus}", role.name),
                _ => format!("`{}` {cpus} for each of {instances}", role.name),
            }
        })
        .collect();
    needs.join(", ")
}

pub(super) fn for_role(roles: &Shares, run: &RunTag, role: &Role) -> Result<Vec<String>, String> {
    (0..role.instances.get()).map(|instance| {
        let name = &role.name;
        let Some(cpus) = roles.get(&instance_key(name, instance)) else {
            return Err(format!(
                "run {} holds no CPUs for instance {instance} of role `{name}`: reserve them for as \
                 many instances of each role as it creates sandboxes of at once",
                run.as_str()
            ));
        };
        Ok(cpus.to_string())
    }).collect()
}
