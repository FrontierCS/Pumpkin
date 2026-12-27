#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use expect_test::expect;
use serde_json::json;

mod delete;

#[test]
fn memory_mib_bound() {
    let most = u64::MAX >> 20;
    let classes = |memory_mib: u64| {
        let raw = json!({
            "region": "us-west-1",
            "images": { "registry": "aws", "roles": "pumpkin/roles", "sandboxd": "pumpkin/sandboxd" },
            "timer": {
                "group": "pumpkin",
                "role_arn": "arn:aws:iam::123456789012:role/pumpkin-timer",
            },
            "classes": { "cpu": {
                "template": "lt-0123456789abcdef0", "version": 1, "vcpus": 8, "memory_mib": memory_mib,
            } },
        });
        let settings = serde_json::from_value::<ec2::Settings>(raw);
        let offered = settings.map(|settings| {
            let classes = settings.classes();
            classes[&schema::ir::Name::from_static("cpu")]
                .offers
                .memory_bytes
        });
        format!("{memory_mib} MiB: {offered:?}")
    };
    expect![[r#"
        17592186044415 MiB: Ok(18077809184977453056)
        17592186044416 MiB: Err(Error("`memory_mib` is 17592186044416: give at most 17592186044415, the most MiB whose bytes fit in 64 bits", line: 0, column: 0))"#]]
    .assert_eq(&[classes(most), classes(most + 1)].join("\n"));
}
