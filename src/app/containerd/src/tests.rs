use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};

use prost::Message as _;
use schema::ir::{AbsolutePath, Argv};
use serde_json::Value;

use crate::proto::{
    Any, CreateLeaseRequest, CreateLeaseResponse, CreateTaskRequest, DeleteLeaseRequest,
    Descriptor, ImageStore, KillRequest, Lease, Mount, OciRegistry, Platform,
    PrepareSnapshotRequest, RegistryResolver, StreamInit, TYPE_URL_IMAGE_STORE,
    TYPE_URL_OCI_REGISTRY, TYPE_URL_STREAM_INIT, UnpackConfiguration, WaitResponse,
};
use crate::spec::build_oci_spec_json;
use crate::{BindMount, Confinement, ContainerSpec, DEFAULT_PIDS_LIMIT, NetworkMode};

mod transport;

fn sample_confinement(network: NetworkMode) -> Confinement {
    Confinement {
        uid: NonZeroU32::MIN.saturating_add(4241),
        gid: NonZeroU32::MIN.saturating_add(4242),
        cpu_millis: NonZeroU64::MIN.saturating_add(499),
        cpuset: Some("0-1".to_owned()),
        memory_bytes: NonZeroU64::MIN.saturating_add((256 << 20) - 1),
        pids_limit: DEFAULT_PIDS_LIMIT,
        network,
    }
}

fn sample_spec(network: NetworkMode) -> ContainerSpec {
    let Ok(argv) = Argv::try_from(vec![
        "/.pumpkin/sandboxd".to_owned(),
        "/.pumpkin/gateway/s".to_owned(),
    ]) else {
        unreachable!("literal test argv is valid");
    };
    ContainerSpec {
        confinement: sample_confinement(network),
        argv,
        cwd: AbsolutePath::root(),
        env: vec!["PATH=/usr/local/bin:/usr/bin:/bin".to_owned()],
        mounts: vec![
            BindMount {
                source: AbsolutePath::from_static("/opt/pumpkin/sandboxd"),
                destination: AbsolutePath::from_static("/.pumpkin/sandboxd"),
                read_only: true,
            },
            BindMount {
                source: AbsolutePath::from_static("/run/pumpkin/gw"),
                destination: AbsolutePath::from_static("/.pumpkin/gateway"),
                read_only: false,
            },
        ],
        cgroups_path: Some("/pumpkin/test-1".to_owned()),
        hostname: Some("sandbox-1".to_owned()),
    }
}

#[test]
fn oci_spec_enforces_process_and_cgroup_limits() {
    let bytes = build_oci_spec_json(&sample_spec(NetworkMode::None)).unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(json["ociVersion"], "1.0.2");
    assert_eq!(json["root"]["path"], "rootfs");
    assert_eq!(json["root"]["readonly"], false);
    assert_eq!(json["hostname"], "sandbox-1");

    let proc = &json["process"];
    assert_eq!(proc["terminal"], false);
    assert_eq!(proc["user"]["uid"], 4242);
    assert_eq!(proc["user"]["gid"], 4243);
    assert_eq!(proc["user"]["additionalGids"], Value::Array(vec![]));
    assert_eq!(proc["noNewPrivileges"], true);
    assert_eq!(proc["cwd"], "/");
    assert_eq!(
        proc["args"],
        serde_json::json!(["/.pumpkin/sandboxd", "/.pumpkin/gateway/s"])
    );

    for set in [
        "bounding",
        "effective",
        "inheritable",
        "permitted",
        "ambient",
    ] {
        assert_eq!(
            proc["capabilities"][set],
            Value::Array(vec![]),
            "capability set {set} must be empty"
        );
    }

    assert_eq!(
        proc["rlimits"],
        serde_json::json!([{ "type": "RLIMIT_CORE", "hard": 0, "soft": 0 }])
    );

    let linux = &json["linux"];
    assert_eq!(linux["cgroupsPath"], "/pumpkin/test-1");
    assert_eq!(linux["resources"]["cpu"]["quota"], 50_000);
    assert_eq!(linux["resources"]["cpu"]["period"], 100_000);
    assert_eq!(linux["resources"]["cpu"]["cpus"], "0-1");
    assert_eq!(linux["resources"]["memory"]["limit"], 256 << 20);
    assert_eq!(linux["resources"]["memory"]["swap"], 256 << 20);
    assert_eq!(linux["resources"]["pids"]["limit"], 4096);
    assert_eq!(
        linux["resources"]["devices"],
        serde_json::json!([{ "allow": false, "access": "rwm" }])
    );
}

#[test]
fn oci_spec_configures_mounts_and_paths() {
    let bytes = build_oci_spec_json(&sample_spec(NetworkMode::None)).unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();

    let mounts = json["mounts"].as_array().unwrap();
    let mount_by_dest = |dest: &str| {
        mounts
            .iter()
            .find(|m| m["destination"] == dest)
            .unwrap_or_else(|| panic!("missing mount at {dest}"))
    };

    for std_dest in [
        "/proc",
        "/dev",
        "/dev/pts",
        "/dev/shm",
        "/dev/mqueue",
        "/sys",
        "/sys/fs/cgroup",
    ] {
        let _ = mount_by_dest(std_dest);
    }

    let pumpkin = mount_by_dest("/pumpkin");
    assert_eq!(pumpkin["type"], "tmpfs");
    let pumpkin_opts: Vec<&str> = pumpkin["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(pumpkin_opts.contains(&"exec"));
    assert!(pumpkin_opts.contains(&"uid=4242"));
    assert!(pumpkin_opts.contains(&"gid=4243"));
    assert!(pumpkin_opts.contains(&"mode=0755"));
    assert!(pumpkin_opts.contains(&format!("size={}", schema::sandbox::PUMPKIN_BYTES).as_str()));

    let tmp = mount_by_dest("/tmp");
    assert_eq!(tmp["type"], "tmpfs");
    let tmp_opts: Vec<&str> = tmp["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(tmp_opts.contains(&"ro"));
    assert!(tmp_opts.contains(&"noexec"));

    let sandboxd = mount_by_dest("/.pumpkin/sandboxd");
    assert_eq!(sandboxd["type"], "bind");
    assert_eq!(sandboxd["source"], "/opt/pumpkin/sandboxd");
    assert_eq!(sandboxd["options"], serde_json::json!(["rbind", "ro"]));

    let gateway = mount_by_dest("/.pumpkin/gateway");
    assert_eq!(gateway["type"], "bind");
    assert_eq!(gateway["source"], "/run/pumpkin/gw");
    assert_eq!(gateway["options"], serde_json::json!(["rbind", "rw"]));

    let linux = &json["linux"];
    assert!(linux["maskedPaths"].as_array().unwrap().len() >= 12);
    assert_eq!(
        linux["readonlyPaths"],
        serde_json::json!([
            "/proc/bus",
            "/proc/fs",
            "/proc/irq",
            "/proc/sys",
            "/proc/sysrq-trigger"
        ])
    );
}

#[test]
fn oci_spec_network_namespace_modes() {
    let private_bytes = build_oci_spec_json(&sample_spec(NetworkMode::None)).unwrap();
    let private_json: Value = serde_json::from_slice(&private_bytes).unwrap();
    let private_ns = private_json["linux"]["namespaces"].as_array().unwrap();
    let ns_types: Vec<&str> = private_ns
        .iter()
        .map(|ns| ns["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        ns_types,
        vec!["pid", "ipc", "uts", "mount", "cgroup", "network"]
    );
    let private_net = private_ns
        .iter()
        .find(|ns| ns["type"] == "network")
        .unwrap();
    assert!(private_net.get("path").is_none());

    let joined_path = AbsolutePath::from_static("/var/run/netns/pumpkin-ec2");
    let joined_bytes =
        build_oci_spec_json(&sample_spec(NetworkMode::Namespace(joined_path))).unwrap();
    let joined_json: Value = serde_json::from_slice(&joined_bytes).unwrap();
    let joined_net = joined_json["linux"]["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ns| ns["type"] == "network")
        .unwrap();
    assert_eq!(joined_net["path"], "/var/run/netns/pumpkin-ec2");
}

#[test]
fn seccomp_profile_matches_containerd_defaults() {
    let bytes = build_oci_spec_json(&sample_spec(NetworkMode::None)).unwrap();
    let spec: Value = serde_json::from_slice(&bytes).unwrap();
    let json = &spec["linux"]["seccomp"];

    assert_eq!(json["defaultAction"], "SCMP_ACT_ERRNO");
    assert_eq!(
        json["architectures"],
        serde_json::json!(["SCMP_ARCH_X86_64", "SCMP_ARCH_X86", "SCMP_ARCH_X32"])
    );

    let rules = json["syscalls"].as_array().unwrap();
    let base_names: Vec<&str> = rules[0]["names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for expected in [
        "read",
        "write",
        "execve",
        "arch_prctl",
        "modify_ldt",
        "ptrace",
    ] {
        assert!(base_names.contains(&expected), "missing syscall {expected}");
    }
    for forbidden in ["mount", "bpf", "kexec_load", "reboot", "unshare", "setns"] {
        assert!(
            !base_names.contains(&forbidden),
            "privileged syscall {forbidden} must not be in default allowlist"
        );
    }

    let socket_rules: Vec<&Value> = rules
        .iter()
        .filter(|r| r["names"] == serde_json::json!(["socket"]))
        .collect();
    assert_eq!(socket_rules.len(), 7);
    assert_eq!(socket_rules[0]["args"][0]["op"], "SCMP_CMP_LT");
    assert_eq!(socket_rules[0]["args"][0]["value"], 38);
    let eq_domains: Vec<u64> = socket_rules[1..]
        .iter()
        .map(|r| r["args"][0]["value"].as_u64().unwrap())
        .collect();
    assert_eq!(eq_domains, vec![39, 41, 42, 43, 44, 45]);

    let clone_rule = rules
        .iter()
        .find(|r| r["names"] == serde_json::json!(["clone"]))
        .unwrap();
    assert_eq!(clone_rule["action"], "SCMP_ACT_ALLOW");
    assert_eq!(clone_rule["args"][0]["op"], "SCMP_CMP_MASKED_EQ");
    assert_eq!(clone_rule["args"][0]["value"], 0x7e02_0000_u64);
    assert_eq!(clone_rule["args"][0]["valueTwo"], 0);

    let deny_clone3 = rules
        .iter()
        .find(|r| r["names"] == serde_json::json!(["clone3"]))
        .unwrap();
    assert_eq!(deny_clone3["action"], "SCMP_ACT_ERRNO");
    assert_eq!(deny_clone3["errnoRet"], 38);
}

#[test]
fn oci_spec_preserves_small_cpu_limits() {
    let mut spec = sample_spec(NetworkMode::None);
    for millis in 1..=10 {
        spec.confinement.cpu_millis = NonZeroU64::new(millis).unwrap();
        let bytes = build_oci_spec_json(&spec).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let cpu = &json["linux"]["resources"]["cpu"];
        let quota = cpu["quota"].as_u64().unwrap();
        let period = cpu["period"].as_u64().unwrap();
        assert!(quota >= 1_000, "{cpu}");
        assert!((100_000..=1_000_000).contains(&period), "{cpu}");
        assert_eq!(quota * 1_000, period * millis);
        if millis == 10 {
            assert_eq!(period, 100_000);
        }
    }
}

#[test]
fn oci_spec_rejects_overflowing_resource_limits() {
    let mut huge_cpu = sample_spec(NetworkMode::None);
    huge_cpu.confinement.cpu_millis = NonZeroU64::MAX;
    assert!(
        build_oci_spec_json(&huge_cpu)
            .unwrap_err()
            .contains("quota")
    );

    let mut huge_mem = sample_spec(NetworkMode::None);
    huge_mem.confinement.memory_bytes = NonZeroU64::MAX;
    assert!(
        build_oci_spec_json(&huge_mem)
            .unwrap_err()
            .contains("memory")
    );
}

#[test]
fn protobuf_wire_tags_for_core_messages() {
    let desc = Descriptor {
        media_type: "m".to_owned(),
        digest: "d".to_owned(),
        size: 7,
        annotations: BTreeMap::from([("k".to_owned(), "v".to_owned())]),
    };
    let encoded = desc.encode_to_vec();
    let expected: &[u8] = &[
        0x0a, 0x01, b'm', // tag 1, len-delimited
        0x12, 0x01, b'd', // tag 2, len-delimited
        0x18, 0x07, // tag 3, varint 7
        0x2a, 0x06, 0x0a, 0x01, b'k', 0x12, 0x01, b'v', // tag 5, map entry
    ];
    assert_eq!(encoded, expected);
    assert_eq!(Descriptor::decode(encoded.as_slice()).unwrap(), desc);

    let task_req = CreateTaskRequest {
        container_id: "c".to_owned(),
        rootfs: vec![Mount {
            r#type: "overlay".to_owned(),
            source: "overlay".to_owned(),
            target: String::new(),
            options: vec!["ro".to_owned()],
        }],
        stdin: String::new(),
        stdout: "file:///a".to_owned(),
        stderr: "file:///a".to_owned(),
        terminal: true,
        checkpoint: None,
        options: None,
        runtime_path: String::new(),
    };
    let encoded = task_req.encode_to_vec();
    assert_eq!(encoded[0], 0x0a);
    assert_eq!(encoded[3], 0x1a);
    assert_eq!(
        CreateTaskRequest::decode(encoded.as_slice()).unwrap(),
        task_req
    );

    let snap = PrepareSnapshotRequest {
        snapshotter: "overlayfs".to_owned(),
        key: "k".to_owned(),
        parent: "p".to_owned(),
        labels: BTreeMap::new(),
    };
    assert_eq!(
        PrepareSnapshotRequest::decode(snap.encode_to_vec().as_slice()).unwrap(),
        snap
    );

    let kill = KillRequest {
        container_id: "box-1".to_owned(),
        exec_id: String::new(),
        signal: 9,
        all: true,
    };
    assert_eq!(
        KillRequest::decode(kill.encode_to_vec().as_slice()).unwrap(),
        kill
    );

    let wait = WaitResponse {
        exit_status: 137,
        exited_at: None,
    };
    assert_eq!(
        WaitResponse::decode(wait.encode_to_vec().as_slice()).unwrap(),
        wait
    );
}

#[test]
fn protobuf_wire_tags_for_leases() {
    let lease_req = CreateLeaseRequest {
        id: "l".to_owned(),
        labels: BTreeMap::from([("k".to_owned(), "v".to_owned())]),
    };
    let encoded_lease = lease_req.encode_to_vec();
    let expected_lease: &[u8] = &[
        0x0a, 0x01, b'l', // tag 1, len-delimited
        0x1a, 0x06, 0x0a, 0x01, b'k', 0x12, 0x01, b'v', // tag 3, map entry
    ];
    assert_eq!(encoded_lease, expected_lease);
    assert_eq!(
        CreateLeaseRequest::decode(encoded_lease.as_slice()).unwrap(),
        lease_req
    );

    // CreateLeaseResponse decodes Lease.id even when server includes created_at (tag 2) and labels.
    let raw_lease_resp: &[u8] = &[
        0x0a, 0x0f, // field 1 (Lease), len 15
        0x0a, 0x03, b'l', b'-', b'1', // Lease.id (tag 1) = "l-1"
        0x12, 0x02, 0x08, 0x01, // Lease.created_at (tag 2, skipped)
        0x1a, 0x04, 0x0a, 0x00, 0x12, 0x00, // Lease.labels (tag 3, skipped)
    ];
    assert_eq!(
        CreateLeaseResponse::decode(raw_lease_resp).unwrap(),
        CreateLeaseResponse {
            lease: Some(Lease {
                id: "l-1".to_owned(),
            }),
        }
    );

    let del_lease = DeleteLeaseRequest {
        id: "l".to_owned(),
        sync: true,
    };
    assert_eq!(del_lease.encode_to_vec(), &[0x0a, 0x01, b'l', 0x10, 0x01]);
    assert_eq!(
        DeleteLeaseRequest::decode(del_lease.encode_to_vec().as_slice()).unwrap(),
        del_lease
    );
}

#[test]
fn protobuf_wire_tags_for_transfer() {
    let store = ImageStore {
        name: "img".to_owned(),
        labels: BTreeMap::new(),
        platforms: vec![Platform {
            os: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            variant: String::new(),
            os_version: String::new(),
            os_features: Vec::new(),
        }],
        all_metadata: false,
        manifest_limit: 0,
        unpacks: vec![UnpackConfiguration {
            platform: None,
            snapshotter: "overlayfs".to_owned(),
        }],
    };
    let encoded = store.encode_to_vec();
    assert!(encoded.contains(&0x52));
    assert_eq!(ImageStore::decode(encoded.as_slice()).unwrap(), store);

    let any_reg = Any::pack(
        TYPE_URL_OCI_REGISTRY,
        &OciRegistry {
            reference: "ghcr.io/org/app:v1".to_owned(),
            resolver: Some(RegistryResolver {
                auth_stream: "s1".to_owned(),
                headers: BTreeMap::new(),
                host_dir: String::new(),
                default_scheme: "https".to_owned(),
                http_debug: 0,
                logs_stream: String::new(),
            }),
        },
    );
    assert_eq!(any_reg.type_url, "containerd.types.transfer.OCIRegistry");
    assert_eq!(
        OciRegistry::decode(any_reg.value.as_slice())
            .unwrap()
            .reference,
        "ghcr.io/org/app:v1"
    );
    assert_eq!(
        Any::pack(TYPE_URL_IMAGE_STORE, &store).type_url,
        "containerd.types.transfer.ImageStore"
    );
    assert_eq!(
        Any::pack(
            TYPE_URL_STREAM_INIT,
            &StreamInit {
                id: "s1".to_owned()
            }
        )
        .type_url,
        "containerd.services.streaming.v1.StreamInit"
    );
}

use std::fs;

use test_support::TestDir;

use super::{check_cgroup_v2_in, check_seccomp_in};

#[test]
fn cgroup_v2_preflight_checks_controllers_and_swap() {
    let dir = TestDir::new();
    let root = dir.path();

    assert!(check_cgroup_v2_in(root, "0::/user.slice\n", false).is_err());

    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    let user_slice = root.join("user.slice");
    fs::create_dir_all(&user_slice).unwrap();
    assert!(
        check_cgroup_v2_in(root, "0::/user.slice\n", false)
            .unwrap_err()
            .contains("memory.swap.max")
    );

    fs::write(user_slice.join("memory.swap.max"), "max\n").unwrap();
    assert!(check_cgroup_v2_in(root, "0::/user.slice\n", false).is_ok());
    assert!(
        check_cgroup_v2_in(root, "0::/user.slice\n", true)
            .unwrap_err()
            .contains("cpuset")
    );

    fs::write(root.join("cgroup.controllers"), "cpuset cpu memory pids\n").unwrap();
    assert!(check_cgroup_v2_in(root, "0::/\n", true).is_ok());
}

#[test]
fn seccomp_preflight_checks_proc_status() {
    assert!(check_seccomp_in("Name:\tpumpkin\nSeccomp:\t0\n").is_ok());
    assert!(check_seccomp_in("Name:\tpumpkin\nSeccomp:\t2\n").is_ok());
    let missing = check_seccomp_in("Name:\tpumpkin\nPid:\t1\n").unwrap_err();
    assert!(missing.contains("CONFIG_SECCOMP"), "{missing}");
}
