//! Whole-core CPU reservation across concurrent Pumpkin runs on one host.
//!
//! Each engine keeps a lock-coordinated ledger directory of `<run>.json` files. The reserving
//! driver holds an exclusive `flock` on its entry until exit, so the kernel releases cores
//! automatically on crash. The ledger coordinates Pumpkin runs on one daemon, not hostile users or
//! unrelated containers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::num::NonZeroU64;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use provider::{Reservation, Role, RunTag};
use schema::ir::{CpuFlag, MILLIS_PER_CPU};
use serde::{Deserialize, Serialize};
use stdx::Context;

use super::allocation::{self, CpuList, Shares, lay_out, needs};

// `/var/tmp` rather than `/dev/shm`, where systemd-logind (`RemoveIPC=yes`) unlinks files when a
// user's last session ends. Stale entries after reboot are unlocked and swept by the next reserve.
const LEDGERS: &str = "/var/tmp/pumpkin-cpus";

// Sticky bit lets every user add entries without deleting another user's.
const LEDGER_MODE: u32 = 0o1777;

const ENTRY_MODE: u32 = 0o644;

const ONLINE: &str = "/sys/devices/system/cpu/online";

const CPUINFO: &str = "/proc/cpuinfo";

#[derive(Debug)]
pub(crate) struct Cpus {
    pub(super) cores: Vec<Vec<u32>>,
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

// Omit `deny_unknown_fields` because different Pumpkin versions share the ledger.
#[derive(Serialize, Deserialize)]
struct EntryJson {
    roles: Shares,
}

pub(crate) fn reserve(
    cpus: &Cpus,
    run: &RunTag,
    phases: &[Vec<Role>],
) -> Result<Reservation, String> {
    // Check total machine capacity before contention so impossible runs report a clear error.
    let (_, needed) = allocation::capacity(&cpus.cores, phases)?;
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
    let Some((shares, _)) = lay_out(&free, phases) else {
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
    let entry = write_entry(&ledger, run, &EntryJson { roles: shares })?;
    // Entry lock now holds the cores; release the directory lock.
    drop(ledger);
    Ok(Reservation::new(entry))
}

pub(crate) fn shares(cpus: &Cpus, run: &RunTag, role: &Role) -> Result<Vec<String>, String> {
    let path = entry_path(&cpus.ledger, run);
    let text = fs::read_to_string(&path).map_err(|error| match error.kind() {
        ErrorKind::NotFound => format!(
            "run {} holds no CPUs, as {} has no entry for it: reserve them before creating its \
             sandboxes",
            run.as_str(),
            cpus.ledger.display()
        ),
        _ => format!("{}: {error}", path.display()),
    })?;
    let entry = parse_entry(&path, &text)?;
    allocation::for_role(&entry.roles, run, role)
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
                let cpus = roles.into_values().flat_map(|share| share.0).collect();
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
