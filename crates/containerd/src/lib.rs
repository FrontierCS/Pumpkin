//! A containerd gRPC client and confined OCI runtime spec builder for local and EC2 sandboxes.
//! [`operation`] drives creation and cleanup on a nonblocking stream.

mod containers;
mod h2;
pub use h2::simulation;
mod hpack;
#[cfg(all(target_os = "linux", feature = "live"))]
mod images;
#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
pub mod operation;
pub mod proto;
mod rpc;
mod seccomp;
mod spec;
mod transport;

pub use containers::{ContainerSummary, Creation, RunConfig, TaskState, file_stdio_uri};
pub use hpack::format_grpc_timeout;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use images::{ImageInfo, ListedImage, MANIFEST_MEDIA_TYPES, PullAuth, chain_id};
#[cfg(all(target_os = "linux", feature = "live"))]
pub use linux::{
    Client, Platform, Version, check_cgroup_v2, check_cgroup_v2_in, check_seccomp, check_seccomp_in,
};
pub use spec::{
    BindMount, Confinement, ContainerSpec, DEFAULT_PIDS_LIMIT, NetworkMode, PUMPKIN_TMPFS_BYTES,
    READ_ONLY_TMP, build_oci_spec_json,
};

pub const DEFAULT_SOCKET: &str = "/run/containerd/containerd.sock";
pub const DEFAULT_NAMESPACE: &str = "pumpkin";
pub const SNAPSHOTTER: &str = "overlayfs";
pub const RUNTIME: &str = "io.containerd.runc.v2";

pub fn asset_path(path: &schema::ir::AssetPath) -> Result<(), String> {
    if path.as_str() == READ_ONLY_TMP {
        return Err(format!(
            "each sandbox has an empty read-only tmpfs at `{READ_ONLY_TMP}`"
        ));
    }
    Ok(())
}

pub fn validate_namespace(namespace: &str) -> Result<(), String> {
    transport::parse_namespace(namespace).map(|_| ())
}
