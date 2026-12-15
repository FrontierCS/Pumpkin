//! `ec2-boot`, which refuses user data it can't read before it runs a command. What it runs on
//! an instance, `containerd`, `ip`, `nft`, `busctl` and the metadata's `curl`, runs only on a real
//! instance, so this test leaves it out. The test runs `ec2-boot start` in a directory of its own,
//! below which it keeps its files, as it keeps them below `/` on an instance.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]
#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

use std::fs;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::PermissionsExt as _;
use std::process::Stdio;

use ec2_boot::{Start, USER_DATA_FILE, boot_lines, start_in, user_data};
use expect_test::{Expect, expect};
use schema::ir::User;
use schema::workflow::{MemoryBytes, Resources};
use stdx::process::Environment;
use test_support::TestDir;

/// A time far past every test, in seconds since the Unix epoch.
const LATER: u64 = 4_102_444_800;

/// A directory of one boot's own: `bin`, empty, the boot's whole `PATH`, so that no command it
/// runs is found, and `root`, which the boot runs in.
struct Instance {
    dir: TestDir,
}

impl Instance {
    fn new() -> Self {
        let dir = TestDir::new();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        // As cloud-init makes it, before `ec2-boot` runs.
        fs::create_dir_all(dir.path().join("root/var/lib/cloud/instance")).unwrap();
        fs::create_dir_all(dir.path().join("root/run")).unwrap();
        Self { dir }
    }

    /// Runs `ec2-boot start` with `user_data` as cloud-init keeps it, and returns its exit status
    /// and what it printed to the console.
    fn boot(&self, user_data: &str) -> Vec<String> {
        fs::write(self.root(USER_DATA_FILE), user_data).unwrap();
        let boot = env!("CARGO_BIN_EXE_ec2-boot");
        let mut boot = stdx::process::command(boot, Environment::Inherited);
        boot.arg("start").current_dir(self.dir.path().join("root"));
        boot.env("PATH", self.dir.path().join("bin"));
        let output = (boot.stdin(Stdio::null()).stdout(Stdio::piped()))
            .output()
            .unwrap();
        let console = String::from_utf8(output.stdout).unwrap();
        let mut lines = vec![format!("exit status: {:?}", output.status.code())];
        lines.extend(
            console
                .lines()
                .map(|line| format!("  {}", self.shown(line))),
        );
        lines
    }

    /// The text of the file at `path`, below the directory, or that it is missing.
    fn file(&self, path: &str) -> String {
        let text = fs::read_to_string(self.dir.path().join(path));
        let text = text.map_or_else(|_| "missing".to_owned(), |text| self.shown(&text));
        format!("{path}: {text}")
    }

    /// Where `path`, absolute on an instance, is below the directory the boot runs in.
    fn root(&self, path: &str) -> std::path::PathBuf {
        self.dir
            .path()
            .join("root")
            .join(path.trim_start_matches('/'))
    }

    fn shown(&self, text: &str) -> String {
        text.replace(self.dir.path().to_str().unwrap(), "<dir>")
    }
}

/// Boots with `user_data`, and compares the console and the files left with `expect`.
/// Whatever the user data holds, the boot makes its runtime directory root's alone.
fn check(user_data: &str, expect: &Expect) {
    let instance = Instance::new();
    let mut lines = instance.boot(user_data);
    let attestation_dir = fs::metadata(instance.root("/run/pumpkin")).unwrap();
    assert_eq!(attestation_dir.permissions().mode() & 0o777, 0o700);
    lines.push(instance.file("root/opt/pumpkin/sandboxd"));
    expect.assert_eq(&lines.join("\n"));
}

/// The cloud-config of the user data, which the boot doesn't read.
const CLOUD_CONFIG: &str = "#cloud-config\n{}\n";

/// A start of a role that makes ops and has a model route, whose deadlines are far off.
fn start() -> Start {
    Start {
        hard_end_unix_seconds: LATER,
        pulls_by_unix_seconds: LATER - 3600,
        assets: Vec::new(),
        role_image: "123456789012.dkr.ecr.us-west-1.amazonaws.com/pumpkin/roles@sha256:aa"
            .to_owned(),
        sandboxd_image: "123456789012.dkr.ecr.us-west-1.amazonaws.com/pumpkin/sandboxd@sha256:bb"
            .to_owned(),
        user: User {
            uid: NonZeroU32::new(4242).unwrap(),
            gid: NonZeroU32::new(4243).unwrap(),
        },
        resources: Resources {
            cpu_millis: NonZeroU64::new(1000).unwrap(),
            memory_bytes: MemoryBytes::try_from(NonZeroU64::new(256 << 20).unwrap()).unwrap(),
        },
        credential_helper: Some("ecr-login".to_owned()),
        gateway: "172.31.0.10:7433".parse().unwrap(),
        ops: true,
        model: true,
    }
}

#[test]
fn refuses_a_start_it_cant_read() {
    // A start that doesn't parse, which fails the boot before it runs a command, with its directory
    // root's alone.
    let user_data = user_data(CLOUD_CONFIG, &start()).unwrap();
    let unread = user_data.replacen("{\"hard_end", "{\"registry\":\"\",\"hard_end", 1);
    check(
        &unread,
        &expect![[r#"
            exit status: Some(1)
              pumpkin-ec2: the boot failed: the user data in var/lib/cloud/instance/user-data.txt can't be read: its start can't be read, at line 1 of the start, column 11: expected a start's JSON, as the provider writes it
            root/opt/pumpkin/sandboxd: missing"#]],
    );
}

#[test]
fn ec2_boot_user_data() {
    let start = Start {
        hard_end_unix_seconds: 2,
        pulls_by_unix_seconds: 1,
        assets: Vec::new(),
        role_image: "roles@sha256:aa".to_owned(),
        sandboxd_image: "sandboxd@sha256:bb".to_owned(),
        user: User {
            uid: NonZeroU32::new(4242).unwrap(),
            gid: NonZeroU32::new(4243).unwrap(),
        },
        resources: Resources {
            cpu_millis: NonZeroU64::new(500).unwrap(),
            memory_bytes: MemoryBytes::try_from(NonZeroU64::new(256 << 20).unwrap()).unwrap(),
        },
        credential_helper: None,
        gateway: "172.31.0.10:7433".parse().unwrap(),
        ops: false,
        model: false,
    };
    let outcomes: Vec<String> = [
        "#cloud-config\n{}\n",
        "#cloud-config\n# --pumpkin-ec2-part\n",
    ]
    .into_iter()
    .map(|cloud_config| match user_data(cloud_config, &start) {
        Ok(data) => {
            let read = start_in(&data).unwrap();
            assert_eq!(read.gateway, start.gateway);
            data
        }
        Err(error) => error,
    })
    .collect();
    expect![[r#"
        Content-Type: multipart/mixed; boundary="pumpkin-ec2-part"
        MIME-Version: 1.0

        --pumpkin-ec2-part
        Content-Type: text/cloud-config

        #cloud-config
        {}

        --pumpkin-ec2-part
        Content-Type: application/x-pumpkin-ec2-start

        pumpkin-ec2 start
        {"hard_end_unix_seconds":2,"pulls_by_unix_seconds":1,"role_image":"roles@sha256:aa","sandboxd_image":"sandboxd@sha256:bb","user":{"uid":4242,"gid":4243},"resources":{"cpu_millis":500,"memory_bytes":268435456},"gateway":"172.31.0.10:7433","ops":false,"model":false}
        --pumpkin-ec2-part--

        the user data's cloud-config holds `--pumpkin-ec2-part`, the parts' boundary: expected none"#]]
    .assert_eq(&outcomes.join("\n"));
}

#[test]
fn ec2_boot_console() {
    let outcomes: Vec<String> = [
        "pumpkin-ec2: containerd v2.0.5\n[  OK  ] Started containerd.service.\n",
        "ip-172-31-0-9 login: pumpkin-ec2: the boot's unit ended: success exited 0",
    ]
    .into_iter()
    .map(|console| {
        let lines: Vec<&str> = boot_lines(console).collect();
        format!("{console:?}: {}", lines.join(" | "))
    })
    .collect();
    expect![[r#"
        "pumpkin-ec2: containerd v2.0.5\n[  OK  ] Started containerd.service.\n": pumpkin-ec2: containerd v2.0.5
        "ip-172-31-0-9 login: pumpkin-ec2: the boot's unit ended: success exited 0": pumpkin-ec2: the boot's unit ended: success exited 0"#]]
    .assert_eq(&outcomes.join("\n"));
}

#[test]
fn verifies_every_file_and_its_name_before_mounting() {
    use ec2_boot::asset::{pack, unpack};
    use schema::ir::{AssetFiles, Sha256Digest};
    use sha2::{Digest as _, Sha256};

    let names = [
        ".dockerignore",
        ".wh.data",
        "  words/nested file",
        "Dockerfile",
        "subdir/a\rb",
    ];
    let files: AssetFiles = serde_json::from_value(names.iter().map(|name| {
        serde_json::json!({
            "path": name,
            "url": "https://example.org/private",
            "size": 6,
            "sha256": "sha256:5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        })
    }).collect()).unwrap();
    let mut manifest = Sha256::new();
    for (_, line) in files.manifest() {
        manifest.update(line);
    }
    let digest = Sha256Digest::from(<[u8; 32]>::from(manifest.finalize()));
    let mut payload = Vec::new();
    pack(&files, &mut payload, |_, out| {
        out.extend_from_slice(b"hello\n");
        Ok(())
    })
    .unwrap();
    assert!(!payload.windows(7).any(|bytes| bytes == b"private"));
    let dir = TestDir::new();
    unpack(payload.as_slice(), &digest, |path| {
        let to = dir.path().join(path.as_str());
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        Ok(fs::File::create_new(to).unwrap())
    })
    .unwrap();
    for name in names {
        assert_eq!(fs::read(dir.path().join(name)).unwrap(), b"hello\n");
    }

    let verify = |bytes: &[u8]| unpack(bytes, &digest, |_| Ok(std::io::sink()));
    assert!(verify(&payload[..payload.len() - 1]).is_err());
    *payload.last_mut().unwrap() ^= 1;
    assert!(verify(&payload).unwrap_err().contains("pinned SHA-256"));
    *payload.last_mut().unwrap() ^= 1;
    payload[66] = b'x';
    assert!(verify(&payload).unwrap_err().contains("manifest"));
    payload[66..69].copy_from_slice(b"../");
    let mut created = false;
    assert!(
        unpack(payload.as_slice(), &digest, |_| {
            created = true;
            Ok(std::io::sink())
        })
        .is_err()
    );
    assert!(!created);
}

#[test]
fn repeated_mounts_pull_once_and_share_only_the_verified_directory() {
    let mounts: Vec<_> = ["/opt/model", "/tmp/another model"]
        .map(|dest| ec2_boot::asset::Mount {
            path: dest.to_owned().try_into().unwrap(),
            digest: schema::ir::Sha256Digest::from([3; 32]),
            image: format!("sha256:{}", "ab".repeat(32)).try_into().unwrap(),
        })
        .into();
    let mut pulls = Vec::new();
    let prepared = ec2_boot::asset::mounts("registry/roles@sha256:aa", &mounts, |image, _| {
        pulls.push(image.to_owned());
        Ok(schema::ir::AbsolutePath::from_static("/verified"))
    })
    .unwrap();
    assert_eq!(
        pulls,
        [format!("registry/roles@sha256:{}", "ab".repeat(32))]
    );
    assert_eq!(prepared.len(), 2);
    for (mount, request) in prepared.iter().zip(&mounts) {
        assert_eq!(mount.destination.as_str(), request.path.as_str());
        assert_eq!(mount.source.as_str(), "/verified");
        assert!(mount.read_only);
    }
}
