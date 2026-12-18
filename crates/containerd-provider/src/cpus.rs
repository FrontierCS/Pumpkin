//! Whole-core CPU reservation across concurrent Pumpkin runs on one host.
//!
//! Each engine keeps a lock-coordinated ledger directory of `<run>.json` files. The reserving
//! driver holds an exclusive `flock` on its entry until exit, so the kernel releases cores
//! automatically on crash. The ledger coordinates Pumpkin runs on one daemon, not hostile users or
//! unrelated containers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::num::NonZeroU64;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use provider::{Reservation, Role, RunTag};
use schema::ir::{CpuFlag, MILLIS_PER_CPU, Name};
use schema::workflow::Resources;
use serde::{Deserialize, Serialize};
use stdx::Context;

// `/var/tmp` rather than `/dev/shm`, where systemd-logind (`RemoveIPC=yes`) unlinks files when a
// user's last session ends. Stale entries after reboot are unlocked and swept by the next reserve.
const LEDGERS: &str = "/var/tmp/pumpkin-cpus";

// Sticky bit lets every user add entries without deleting another user's.
const LEDGER_MODE: u32 = 0o1777;

const ENTRY_MODE: u32 = 0o644;

const ONLINE: &str = "/sys/devices/system/cpu/online";

const CPUINFO: &str = "/proc/cpuinfo";

/// Linux CPU list syntax (e.g. `0-3,8`); non-empty when deserialized.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct CpuList(BTreeSet<u32>);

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
    fn parse(text: &str) -> Result<Self, String> {
        let mut cpus = BTreeSet::new();
        let unread = |text: &str| format!("`{text}` is no CPU list: expected one such as `0-3,8`");
        let parts = text.trim().split(',').filter(|part| !part.is_empty());
        for part in parts {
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

#[derive(Debug)]
pub(crate) struct Cpus {
    cores: Vec<Vec<u32>>,
    cpu_millis: NonZeroU64,
    ledger: PathBuf,
}

impl Cpus {
    pub(crate) fn of_machine(engine: &str) -> Result<Self, String> {
        let named = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '_');
        if engine.is_empty() || !engine.chars().all(named) {
            return Err(format!(
                "the ledger ID `{}` must hold only letters, digits, `-`, `:` and `_`",
                engine.escape_debug()
            ));
        }
        let read = |path: &Path| {
            let list = fs::read_to_string(path).context(path.display())?;
            CpuList::parse(&list).context(path.display())
        };
        let online = read(Path::new(ONLINE))?;
        let count = u64::try_from(online.0.len()).unwrap_or(u64::MAX);
        let Some(cpu_millis) = NonZeroU64::new(count.saturating_mul(MILLIS_PER_CPU)) else {
            return Err(format!(
                "{ONLINE} lists no CPU: expected at least one online"
            ));
        };
        let mut cores: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for &cpu in &online.0 {
            let siblings =
                format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
            let siblings = read(Path::new(&siblings))?;
            // Group SMT siblings under their lowest online CPU ID.
            let first = (siblings.0.iter()).find(|sibling| online.0.contains(sibling));
            cores.entry(*first.unwrap_or(&cpu)).or_default().push(cpu);
        }
        Ok(Self {
            cores: cores.into_values().collect(),
            cpu_millis,
            ledger: Path::new(LEDGERS).join(engine),
        })
    }

    pub(crate) fn cpu_millis(&self) -> NonZeroU64 {
        self.cpu_millis
    }
}

pub(crate) fn flags() -> Result<BTreeSet<CpuFlag>, String> {
    let text = fs::read_to_string(CPUINFO).context(CPUINFO)?;
    let lines = text.lines().filter_map(|line| line.split_once(':'));
    let listed = lines.filter(|(key, _)| key.trim_end() == "flags");
    let mut common: Option<BTreeSet<CpuFlag>> = None;
    for (_, flags) in listed {
        let flags = flags
            .split_whitespace()
            .map(|flag| CpuFlag::try_from(flag.to_owned()));
        let flags: BTreeSet<CpuFlag> = flags.collect::<Result<_, _>>().context(CPUINFO)?;
        // Intersect across all CPUs because a sandbox may land on any core.
        common = Some(match common {
            Some(common) => common.intersection(&flags).cloned().collect(),
            None => flags,
        });
    }
    common.ok_or_else(|| {
        format!("{CPUINFO} lists no CPU's flags: expected a `flags` line for each, as x86's has")
    })
}

// Assigns disjoint whole cores within each phase (reusing across non-overlapping phases) and
// returns the peak core count.
fn lay_out(cores: &[&Vec<u32>], phases: &[Vec<Role>]) -> Option<(Vec<(String, CpuList)>, usize)> {
    let mut shares = Vec::new();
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
                shares.push((instance_key(name, instance), share));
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

// Omit `deny_unknown_fields` because different Pumpkin versions share the ledger.
#[derive(Serialize, Deserialize)]
struct EntryJson {
    roles: BTreeMap<String, CpuList>,
}

/// Returns peak whole cores needed by `phases`, failing if they exceed host capacity.
pub(crate) fn fits(cpus: &Cpus, phases: &[Vec<Role>]) -> Result<usize, String> {
    let all: Vec<&Vec<u32>> = cpus.cores.iter().collect();
    let Some((_, needed)) = lay_out(&all, phases) else {
        let cpus_count: usize = cpus.cores.iter().map(Vec::len).sum();
        return Err(format!(
            "the roles that run at once need more whole cores than the {} that sandboxes get, \
             {cpus_count} CPUs in all, as each sandbox holds whole cores for its CPUs ({}): \
             change their needs, or run it where sandboxes are larger",
            all.len(),
            needs(phases)
        ));
    };
    Ok(needed)
}

pub(crate) fn reserve(
    cpus: &Cpus,
    run: &RunTag,
    phases: &[Vec<Role>],
) -> Result<Reservation, String> {
    // Check total machine capacity before contention so impossible runs report a clear error.
    let needed = fits(cpus, phases)?;
    let all: Vec<&Vec<u32>> = cpus.cores.iter().collect();
    let count = all.len();
    let ledger = open_ledger(&cpus.ledger)?;
    let held = held(&ledger)?;
    let in_use: BTreeSet<u32> = held
        .values()
        .flat_map(|cpus| cpus.0.iter().copied())
        .collect();
    let free: Vec<&Vec<u32>> = (all.iter().copied())
        .filter(|core| core.iter().all(|cpu| !in_use.contains(cpu)))
        .collect();
    let Some((laid_out, _)) = lay_out(&free, phases) else {
        let runs: Vec<&str> = held.keys().map(String::as_str).collect();
        let (s, them) = if runs.len() == 1 {
            ("", "it ends")
        } else {
            ("s", "they end")
        };
        return Err(format!(
            "the run's roles need {needed} whole cores at once, to hold their CPUs ({}), and \
             run{s} {} hold {} of the {count} that this machine gives sandboxes: run it once \
             {them}, or give its roles fewer CPUs",
            needs(phases),
            runs.join(", "),
            count - free.len()
        ));
    };
    let mut shares = BTreeMap::new();
    for (key, cpus) in laid_out {
        let twice = shares.insert(key.clone(), cpus);
        assert!(twice.is_none(), "instance `{key}` is named twice");
    }
    let entry = write_entry(&ledger, run, &EntryJson { roles: shares })?;
    // Entry lock now holds the cores; release the directory lock.
    drop(ledger);
    Ok(Reservation::new(entry))
}

fn needs(phases: &[Vec<Role>]) -> String {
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

pub(crate) fn share(
    cpus: &Cpus,
    run: &RunTag,
    role: &Name,
    instance: u32,
) -> Result<CpuList, String> {
    let path = entry_path(&cpus.ledger, run);
    let text = fs::read_to_string(&path).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            format!(
                "run {} holds no CPUs, as {} has no entry for it: reserve them before creating \
                 its sandboxes",
                run.as_str(),
                cpus.ledger.display()
            )
        } else {
            format!("{}: {error}", path.display())
        }
    })?;
    let EntryJson { mut roles } = parse_entry(&path, &text)?;
    let Some(cpus) = roles.remove(&instance_key(role, instance)) else {
        return Err(format!(
            "run {} holds no CPUs for instance {instance} of role `{role}`: reserve them for as \
             many instances of each role as it creates sandboxes of at once",
            run.as_str()
        ));
    };
    Ok(cpus)
}

struct Ledger<'p> {
    path: &'p Path,
    _locked: File,
}

fn open_ledger(path: &Path) -> Result<Ledger<'_>, String> {
    for dir in [Path::new(LEDGERS), path] {
        let unmade = |error| {
            format!(
                "the CPU ledger {} can't be made: {error}: expected /var/tmp to be a directory \
                 every user may write, as Linux makes it",
                dir.display()
            )
        };
        match fs::create_dir(dir) {
            Ok(()) => {
                // Explicit chmod bypasses the process umask.
                fs::set_permissions(dir, Permissions::from_mode(LEDGER_MODE)).map_err(unmade)?;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(unmade(error)),
        }
    }
    let dir = File::open(path).context(path.display())?;
    dir.lock().context(path.display())?;
    Ok(Ledger { path, _locked: dir })
}

fn held(ledger: &Ledger<'_>) -> Result<BTreeMap<String, CpuList>, String> {
    let mut held = BTreeMap::new();
    let at = ledger.path.display();
    for entry in fs::read_dir(ledger.path).context(&at)? {
        let path = entry.context(&at)?.path();
        let Some(run) = (path.file_name().and_then(|name| name.to_str()))
            .and_then(|name| name.strip_suffix(".json"))
            .map(str::to_owned)
        else {
            return Err(format!(
                "{} is no entry of the CPU ledger, which holds only `<run>.json`s: remove it",
                path.display()
            ));
        };
        let file = File::open(&path).context(path.display())?;
        // Live runs hold an exclusive lock; unlocked entries are stale.
        match file.try_lock_shared() {
            Ok(()) => {
                let _ = fs::remove_file(&path);
            }
            Err(TryLockError::WouldBlock) => {
                let text = fs::read_to_string(&path).context(path.display())?;
                let EntryJson { roles } = parse_entry(&path, &text)?;
                let cpus: BTreeSet<u32> = roles.into_values().flat_map(|share| share.0).collect();
                held.insert(run, CpuList(cpus));
            }
            Err(TryLockError::Error(error)) => return Err(error).context(path.display()),
        }
    }
    Ok(held)
}

fn write_entry(ledger: &Ledger<'_>, run: &RunTag, json: &EntryJson) -> Result<File, String> {
    let path = entry_path(ledger.path, run);
    let file = (OpenOptions::new().write(true).create_new(true))
        .mode(ENTRY_MODE)
        .open(&path)
        .context(path.display())?;
    file.set_permissions(Permissions::from_mode(ENTRY_MODE))
        .context(path.display())?;
    let locked = file.lock().map_err(|error| error.to_string());
    let written =
        locked.and_then(|()| serde_json::to_writer(&file, json).map_err(|error| error.to_string()));
    if let Err(error) = written {
        let _ = fs::remove_file(&path);
        return Err(format!("{}: {error}", path.display()));
    }
    Ok(file)
}

fn entry_path(ledger: &Path, run: &RunTag) -> PathBuf {
    ledger.join(format!("{}.json", run.as_str()))
}

fn parse_entry(path: &Path, text: &str) -> Result<EntryJson, String> {
    serde_json::from_str(text).map_err(|error| {
        format!(
            "{} isn't an entry of the CPU ledger of the form expected: {error}: remove it once \
             the run it names has ended",
            path.display()
        )
    })
}
