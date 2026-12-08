//! OCI runtime specification builder enforcing Pumpkin's sandbox confinement invariants.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;

use schema::ir::MILLIS_PER_CPU;
use schema::sandbox::{PUMPKIN_BYTES, pumpkin_dir};
use serde::Serialize;

use crate::seccomp::{LinuxSeccomp, default_seccomp_x86_64};

pub const DEFAULT_PIDS_LIMIT: NonZeroU64 = NonZeroU64::MIN.saturating_add(4095);

pub const CPU_PERIOD_MICROS: u64 = 100_000;

const MICROS_PER_CPU_MILLI: u64 = CPU_PERIOD_MICROS / MILLIS_PER_CPU;
const _: () = assert!(CPU_PERIOD_MICROS.is_multiple_of(MILLIS_PER_CPU));

pub const READ_ONLY_TMP: &str = "/tmp";

pub const PUMPKIN_TMPFS_BYTES: u64 = PUMPKIN_BYTES;

const OCI_VERSION: &str = "1.0.2";

// Default masked paths from containerd (`cachedDefaultLinuxMaskedPaths`):
// https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/pkg/oci/spec.go#L262-L279
const MASKED_PATHS: &[&str] = &[
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/proc/sched_debug",
    "/sys/firmware",
    "/sys/devices/virtual/powercap",
    "/proc/scsi",
];

// Default read-only paths from containerd (`populateDefaultUnixSpec`):
// https://github.com/containerd/containerd/blob/8a9c72699b5a29daa94cbf1bfe270f1bd1b52d12/pkg/oci/spec.go#L196-L202
const READONLY_PATHS: &[&str] = &[
    "/proc/bus",
    "/proc/fs",
    "/proc/irq",
    "/proc/sys",
    "/proc/sysrq-trigger",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkMode {
    /// Fresh private network namespace with loopback only.
    None,
    /// Existing persisted network namespace at this host path (e.g. EC2).
    Namespace(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindMount {
    pub source: PathBuf,
    pub destination: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confinement {
    pub uid: NonZeroU32,
    pub gid: NonZeroU32,
    pub cpu_millis: NonZeroU64,
    pub cpuset: Option<String>,
    pub memory_bytes: NonZeroU64,
    pub pids_limit: NonZeroU64,
    pub network: NetworkMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerSpec {
    pub confinement: Confinement,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<String>,
    pub mounts: Vec<BindMount>,
    pub cgroups_path: Option<String>,
    pub hostname: Option<String>,
}

// JSON structs match OCI runtime-spec field names verbatim:
// https://github.com/opencontainers/runtime-spec/blob/92249139eea7161e13745abd4cb6d0ea02a3227a/specs-go/config.go
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OciSpec<'a> {
    oci_version: &'static str,
    process: OciProcess<'a>,
    root: OciRoot,
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<&'a str>,
    mounts: Vec<OciMount>,
    linux: OciLinux<'a>,
}

#[derive(Serialize)]
struct OciRoot {
    path: &'static str,
    readonly: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OciProcess<'a> {
    terminal: bool,
    user: OciUser,
    args: &'a [String],
    env: &'a [String],
    cwd: &'a str,
    capabilities: OciCapabilities,
    rlimits: [OciRlimit; 1],
    no_new_privileges: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OciUser {
    uid: u32,
    gid: u32,
    additional_gids: &'static [u32],
}

#[derive(Serialize)]
struct OciCapabilities {
    bounding: &'static [&'static str],
    effective: &'static [&'static str],
    inheritable: &'static [&'static str],
    permitted: &'static [&'static str],
    ambient: &'static [&'static str],
}

#[derive(Serialize)]
struct OciRlimit {
    #[serde(rename = "type")]
    kind: &'static str,
    hard: u64,
    soft: u64,
}

#[derive(Serialize)]
struct OciMount {
    destination: String,
    #[serde(rename = "type")]
    kind: &'static str,
    source: String,
    options: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OciLinux<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    cgroups_path: Option<&'a str>,
    namespaces: Vec<OciNamespace<'a>>,
    resources: OciResources<'a>,
    masked_paths: &'static [&'static str],
    readonly_paths: &'static [&'static str],
    seccomp: LinuxSeccomp,
}

#[derive(Serialize)]
struct OciNamespace<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
}

#[derive(Serialize)]
struct OciResources<'a> {
    devices: [OciDeviceCgroup; 1],
    memory: OciMemory,
    cpu: OciCpu<'a>,
    pids: OciPids,
}

#[derive(Serialize)]
struct OciDeviceCgroup {
    allow: bool,
    access: &'static str,
}

#[derive(Serialize)]
struct OciMemory {
    limit: i64,
    swap: i64,
}

#[derive(Serialize)]
struct OciCpu<'a> {
    quota: i64,
    period: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpus: Option<&'a str>,
}

#[derive(Serialize)]
struct OciPids {
    limit: i64,
}

/// Builds a confined OCI runtime specification and serializes it as compact JSON for containerd.
pub fn build_oci_spec_json(input: &ContainerSpec) -> Result<Vec<u8>, String> {
    if input.args.is_empty() {
        return Err("the container command `args` is empty: give an executable to run".to_owned());
    }
    if !input.cwd.starts_with('/') {
        return Err(format!(
            "container working directory `{}` is not absolute: start it with `/`",
            input.cwd.escape_debug()
        ));
    }

    let spec = OciSpec {
        oci_version: OCI_VERSION,
        process: build_process(input),
        root: OciRoot {
            path: "rootfs",
            readonly: false,
        },
        hostname: input.hostname.as_deref(),
        mounts: build_mounts(&input.confinement, &input.mounts)?,
        linux: build_linux(&input.confinement, input.cgroups_path.as_deref())?,
    };
    serde_json::to_vec(&spec)
        .map_err(|error| format!("serializing the OCI runtime spec failed: {error}"))
}

fn build_process(input: &ContainerSpec) -> OciProcess<'_> {
    OciProcess {
        terminal: false,
        user: OciUser {
            uid: input.confinement.uid.get(),
            gid: input.confinement.gid.get(),
            additional_gids: &[],
        },
        args: &input.args,
        env: &input.env,
        cwd: &input.cwd,
        capabilities: OciCapabilities {
            bounding: &[],
            effective: &[],
            inheritable: &[],
            permitted: &[],
            ambient: &[],
        },
        rlimits: [OciRlimit {
            kind: "RLIMIT_CORE",
            hard: 0,
            soft: 0,
        }],
        no_new_privileges: true,
    }
}

fn build_mounts(confinement: &Confinement, extra: &[BindMount]) -> Result<Vec<OciMount>, String> {
    let mut mounts = standard_mounts(confinement);
    for bind in extra {
        mounts.push(build_bind_mount(bind)?);
    }
    Ok(mounts)
}

const STANDARD_MOUNTS: &[(&str, &str, &str, &[&str])] = &[
    ("/proc", "proc", "proc", &["nosuid", "noexec", "nodev"]),
    (
        "/dev",
        "tmpfs",
        "tmpfs",
        &["nosuid", "strictatime", "mode=755", "size=65536k"],
    ),
    (
        "/dev/pts",
        "devpts",
        "devpts",
        &[
            "nosuid",
            "noexec",
            "newinstance",
            "ptmxmode=0666",
            "mode=0620",
            "gid=5",
        ],
    ),
    (
        "/dev/shm",
        "tmpfs",
        "shm",
        &["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"],
    ),
    (
        "/dev/mqueue",
        "mqueue",
        "mqueue",
        &["nosuid", "noexec", "nodev"],
    ),
    (
        "/sys",
        "sysfs",
        "sysfs",
        &["nosuid", "noexec", "nodev", "ro"],
    ),
    (
        "/sys/fs/cgroup",
        "cgroup",
        "cgroup",
        &["nosuid", "noexec", "nodev", "relatime", "ro"],
    ),
    (
        READ_ONLY_TMP,
        "tmpfs",
        "tmpfs",
        &["nosuid", "noexec", "nodev", "ro"],
    ),
];

fn standard_mounts(confinement: &Confinement) -> Vec<OciMount> {
    let uid_opt = format!("uid={}", confinement.uid.get());
    let gid_opt = format!("gid={}", confinement.gid.get());
    let size_opt = format!("size={PUMPKIN_TMPFS_BYTES}");
    let mut mounts: Vec<OciMount> = STANDARD_MOUNTS
        .iter()
        .map(|&(dest, kind, src, opts)| OciMount {
            destination: dest.to_owned(),
            kind,
            source: src.to_owned(),
            options: opts.iter().map(|&opt| opt.to_owned()).collect(),
        })
        .collect();
    mounts.push(OciMount {
        destination: pumpkin_dir().as_str().to_owned(),
        kind: "tmpfs",
        source: "tmpfs".to_owned(),
        options: vec![
            "nosuid".to_owned(),
            "nodev".to_owned(),
            "exec".to_owned(),
            uid_opt,
            gid_opt,
            "mode=0755".to_owned(),
            size_opt,
        ],
    });
    mounts
}

fn build_bind_mount(bind: &BindMount) -> Result<OciMount, String> {
    if !bind.source.is_absolute() {
        return Err(format!(
            "bind mount source `{}` is not absolute: pass a canonical host path",
            bind.source.display()
        ));
    }
    let source = bind.source.to_str().ok_or_else(|| {
        format!(
            "bind mount source `{}` is not valid UTF-8",
            bind.source.display()
        )
    })?;
    if !bind.destination.starts_with('/') {
        return Err(format!(
            "bind mount destination `{}` is not absolute: start it with `/`",
            bind.destination.escape_debug()
        ));
    }
    let access = if bind.read_only { "ro" } else { "rw" };
    Ok(OciMount {
        destination: bind.destination.clone(),
        kind: "bind",
        source: source.to_owned(),
        options: vec!["rbind".to_owned(), access.to_owned()],
    })
}

fn build_linux<'a>(
    confinement: &'a Confinement,
    cgroups_path: Option<&'a str>,
) -> Result<OciLinux<'a>, String> {
    let quota_u64 = confinement
        .cpu_millis
        .get()
        .checked_mul(MICROS_PER_CPU_MILLI)
        .ok_or_else(|| {
            format!(
                "CPU limit {} cpu_millis overflows CFS quota microseconds",
                confinement.cpu_millis
            )
        })?;
    let quota = i64::try_from(quota_u64).map_err(|_| {
        format!(
            "CPU limit {} cpu_millis exceeds OCI signed 64-bit quota range",
            confinement.cpu_millis
        )
    })?;
    let memory_limit = i64::try_from(confinement.memory_bytes.get()).map_err(|_| {
        format!(
            "memory limit {} bytes exceeds OCI signed 64-bit limit range",
            confinement.memory_bytes
        )
    })?;
    let pids_limit = i64::try_from(confinement.pids_limit.get()).map_err(|_| {
        format!(
            "PID limit {} exceeds OCI signed 64-bit limit range",
            confinement.pids_limit
        )
    })?;

    Ok(OciLinux {
        cgroups_path,
        namespaces: build_namespaces(&confinement.network)?,
        resources: OciResources {
            devices: [OciDeviceCgroup {
                allow: false,
                access: "rwm",
            }],
            // OCI `swap` is memory + swap combined, so `swap == limit` sets `memory.swap.max = 0`.
            memory: OciMemory {
                limit: memory_limit,
                swap: memory_limit,
            },
            cpu: OciCpu {
                quota,
                period: CPU_PERIOD_MICROS,
                cpus: confinement.cpuset.as_deref(),
            },
            pids: OciPids { limit: pids_limit },
        },
        masked_paths: MASKED_PATHS,
        readonly_paths: READONLY_PATHS,
        seccomp: default_seccomp_x86_64(),
    })
}

fn build_namespaces(network: &NetworkMode) -> Result<Vec<OciNamespace<'_>>, String> {
    let mut namespaces: Vec<OciNamespace<'_>> = ["pid", "ipc", "uts", "mount", "cgroup"]
        .into_iter()
        .map(|kind| OciNamespace { kind, path: None })
        .collect();
    let net_path = match network {
        NetworkMode::None => None,
        NetworkMode::Namespace(path) => Some(path.to_str().ok_or_else(|| {
            format!(
                "network namespace path `{}` is not valid UTF-8",
                path.display()
            )
        })?),
    };
    namespaces.push(OciNamespace {
        kind: "network",
        path: net_path,
    });
    Ok(namespaces)
}
