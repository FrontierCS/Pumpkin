//! How a delete looks up more instances than one EC2 request names, through an `aws` on `PATH` that
//! gives each call the reply its test queued.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use ec2::Ec2;
use expect_test::expect;
use provider::{RunTag, SandboxId, Sweep as _};
use serde_json::json;
use test_support::TestDir;

const RUN: &str = "pk-delete";

/// An `aws` in `dir` that answers the n-th call after `aws --version` and `aws sts` with `n.json`
/// on standard output, or with `n.fail` on standard error and a failed exit, and records each
/// call's arguments in `calls`.
struct FakeAws {
    dir: PathBuf,
}

impl FakeAws {
    fn new(dir: &Path) -> Self {
        let script = format!(
            r#"#!/bin/sh
case "$1" in
--version) echo aws-cli/2.0.0; exit ;;
sts) echo '{{"Account": "123456789012", "Arn": "arn:aws:iam::123456789012:user/test"}}'; exit ;;
esac
cd '{dir}' || exit 1
n=$(($(cat count) + 1))
echo "$n" > count
echo "$@" >> calls
if [ -e "$n.fail" ]; then cat "$n.fail" >&2; exit 254; fi
if [ -e "$n.json" ]; then cat "$n.json"; else echo '{{}}'; fi
"#,
            dir = dir.display()
        );
        let aws = dir.join("aws");
        fs::write(&aws, script).unwrap();
        fs::set_permissions(&aws, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("count"), "0").unwrap();
        fs::write(dir.join("calls"), "").unwrap();
        Self {
            dir: dir.to_owned(),
        }
    }

    fn fails(&self, call: u32, why: &str) {
        fs::write(self.dir.join(format!("{call}.fail")), why).unwrap();
    }

    fn describes(&self, call: u32, instances: &[(&SandboxId, &str)]) {
        let instances: Vec<_> = (instances.iter())
            .map(|(id, state)| {
                json!({
                    "InstanceId": id.as_str(),
                    "State": { "Name": state },
                    "Tags": [{ "Key": "pumpkin:run", "Value": RUN }],
                })
            })
            .collect();
        let reply = json!({ "Reservations": [{ "Instances": instances }] });
        fs::write(self.dir.join(format!("{call}.json")), reply.to_string()).unwrap();
    }

    /// Each call's command and what it names: the instance IDs of `--filters` or
    /// `--instance-ids`, in order, or the timer of `--name`. More than two IDs show as the first
    /// and last, with how many.
    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.dir.join("calls")).unwrap();
        let calls = calls.lines().map(|call| {
            let args: Vec<&str> = call.split(' ').collect();
            let named = (args.windows(2))
                .find_map(|pair| match pair {
                    ["--filters", filter] => filter.strip_prefix("Name=instance-id,Values="),
                    ["--instance-ids" | "--name", named] => Some(named),
                    _ => None,
                })
                .unwrap();
            let named: Vec<&str> = named.split(',').collect();
            assert!(named.is_sorted_by(|a, b| a < b), "{call}");
            let named = match named[..] {
                [first, .., last] if named.len() > 2 => {
                    format!("{first} to {last}, {}", named.len())
                }
                _ => named.join(" "),
            };
            format!("{} {} {named}", args[0], args[1])
        });
        calls.collect()
    }
}

#[expect(
    unsafe_code,
    reason = "nextest runs each test in a process of its own, whose only other thread, libtest's \
              main thread, waits for the test without reading the environment"
)]
fn on_path(dir: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        [dir.to_owned()]
            .into_iter()
            .chain(std::env::split_paths(&path)),
    );
    // SAFETY: as the lint's reason says, no other thread reads the environment.
    unsafe { std::env::set_var("PATH", path.unwrap()) };
}

fn reached() -> ec2::Reached {
    let settings = json!({
        "region": "us-west-1",
        "images": { "registry": "aws", "roles": "pumpkin/roles", "sandboxd": "pumpkin/sandboxd" },
        "timer": {
            "group": "pumpkin",
            "role_arn": "arn:aws:iam::123456789012:role/pumpkin-timer",
        },
        "classes": {},
    });
    let report = json!({
        "runtime": "ec2",
        "region": "us-west-1",
        "account": "123456789012",
        "caller": "arn:aws:iam::123456789012:user/test",
        "repositories": { "roles": "pumpkin/roles", "sandboxd": "pumpkin/sandboxd" },
        "timer": {
            "group": "pumpkin",
            "role_arn": "arn:aws:iam::123456789012:role/pumpkin-timer",
        },
    });
    let report = serde_json::from_value(report).unwrap();
    Ec2::reach(&serde_json::from_value(settings).unwrap(), &report).unwrap()
}

fn ids(range: std::ops::Range<u32>) -> Vec<SandboxId> {
    range
        .map(|i| SandboxId::from(format!("i-{i:017x}")))
        .collect()
}

#[test]
fn large_deletes_keep_checking_later_instances_after_a_failed_batch() {
    let dir = TestDir::new();
    let aws = FakeAws::new(dir.path());
    on_path(dir.path());
    let (first, middle) = (ids(0..200), ids(200..400));
    let (running, absent) = (ids(400..401), ids(401..402));
    aws.fails(1, "lookup failed");
    let shutting_down: Vec<_> = middle.iter().map(|id| (id, "shutting-down")).collect();
    aws.describes(2, &shutting_down);
    aws.describes(3, &[(&running[0], "running")]);
    aws.fails(5, "wait failed");
    aws.describes(6, &[(&running[0], "terminated")]);

    let mut asked = [&first[..], &middle, &running, &absent].concat();
    asked.push(first[0].clone());
    let run = RunTag::try_from(RUN.to_owned()).unwrap();
    let failed = reached().delete(&run, &asked).unwrap_err();

    expect![[r#"
        ec2 describe-instances i-00000000000000000 to i-000000000000000c7, 200
        ec2 describe-instances i-000000000000000c8 to i-0000000000000018f, 200
        ec2 describe-instances i-00000000000000190 i-00000000000000191
        ec2 terminate-instances i-00000000000000190
        ec2 describe-instances i-000000000000000c8 to i-0000000000000018f, 200
        ec2 describe-instances i-00000000000000190
        scheduler delete-schedule pk-delete.i-00000000000000190
        scheduler delete-schedule pk-delete.i-00000000000000191"#]]
    .assert_eq(&aws.calls().join("\n"));
    for id in &first {
        assert!(failed.why(id).unwrap().contains("lookup failed"));
    }
    for id in &middle {
        assert!(failed.why(id).unwrap().contains("wait failed"));
    }
    for id in running.iter().chain(&absent) {
        assert_eq!(failed.why(id), None);
    }
}
