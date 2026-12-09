//! What `pumpkin-admin check` decides of the controller's instance from what EC2 and IAM describe
//! of it (`instance`, which this binary compiles itself, as the crate keeps it private): each
//! case breaks one part of the description of the instance as deploy/aws makes it, and the
//! snapshot shows each problem, and what goes unchecked.

use std::net::Ipv4Addr;

use aws::ec2::{Instance, InstanceState};
use aws::{InstanceProfile, ProfileRole};
use expect_test::{Expect, expect};

#[path = "../../src/deployment/instance.rs"]
#[expect(dead_code, reason = "these tests leave out what the other checks read")]
mod instance;

use instance::Described;

/// What EC2 and IAM describe of the controller's instance as deploy/aws makes it, running.
fn healthy() -> Described {
    let profile = "arn:aws:iam::123456789012:instance-profile/pumpkin-controller";
    Described {
        instance: Instance {
            instance_id: "i-0123456789abcdef0".to_owned(),
            state: InstanceState::Running,
            launch_time: None,
            private_ip_address: None,
            public_ip_address: Some(Ipv4Addr::new(203, 0, 113, 7)),
            iam_instance_profile_arn: Some(profile.to_owned()),
            tags: Vec::new(),
        },
        profile: Some(Ok(InstanceProfile {
            arn: profile.to_owned(),
            roles: vec![ProfileRole {
                arn: "arn:aws:iam::123456789012:role/pumpkin-controller".to_owned(),
            }],
        })),
    }
}

/// A case: what it stands for, and its edit of the healthy description.
type Case = (&'static str, fn(&mut Described));

/// Checks each case, the healthy description with an edit, against `expect`: the problems that
/// the check reports of the instance, then what it leaves unchecked.
fn check(cases: &[Case], expect: &Expect) {
    let lines = cases.iter().map(|(case, edit)| {
        let mut described = healthy();
        edit(&mut described);
        let problems = described.problems("controller").into_iter();
        let unchecked = described.unchecked("controller", "alice").into_iter();
        let found = (problems.map(|wrong| format!("\n  {wrong}")))
            .chain(unchecked.map(|wrong| format!("\n  unchecked: {wrong}")));
        format!("{case}:{}", found.collect::<String>())
    });
    expect.assert_eq(&lines.collect::<Vec<_>>().join("\n"));
}

#[test]
fn controller_instance() {
    check(
        &[
            ("as deploy/aws makes it", |_| {}),
            ("no instance profile", |it| {
                it.instance.iam_instance_profile_arn = None;
                it.profile = None;
            }),
            ("its profile's read failing", |it| {
                it.profile = Some(Err("denied".to_owned()));
            }),
            ("a profile without a role", |it| {
                if let Some(Ok(profile)) = &mut it.profile {
                    profile.roles.clear();
                }
            }),
            ("running without a public address", |it| {
                it.instance.public_ip_address = None;
            }),
            ("stopped, without a public address", |it| {
                it.instance.state = InstanceState::Stopped;
                it.instance.public_ip_address = None;
            }),
            ("pending", |it| {
                it.instance.state = InstanceState::Pending;
            }),
        ],
        &expect![[r#"
            as deploy/aws makes it:
            no instance profile:
              controller: it has no instance profile, whose role its jobs call AWS with: apply deploy/aws, which gives it one
            its profile's read failing:
              controller: reading its instance profile failed: denied: check with credentials that `pumpkin-admin policy check` allows
            a profile without a role:
              controller: its instance profile arn:aws:iam::123456789012:instance-profile/pumpkin-controller holds no role: give it the controller's, as deploy/aws does
            running without a public address:
              controller: it runs with no public IPv4 address, which its jobs reach AWS and Modal through, and which Modal's tunnels admit: give it one, as its launch by deploy/aws does
            stopped, without a public address:
              unchecked: controller: it is stopped, so its public IPv4 address is unchecked: run `pumpkin ls --controller alice` to start it, then check again
            pending:
              unchecked: controller: it is starting, so its public IPv4 address is unchecked: check again once it runs"#]],
    );
}
