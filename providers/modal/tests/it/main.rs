//! What the Modal provider decides without Modal. This binary compiles the modules that it tests
//! itself, as the crate keeps them private.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::num::NonZeroU64;

use expect_test::{Expect, expect};
use provider::ImageRef;
use schema::ir::{AssetPath, Image};
use schema::workflow::{MemoryBytes, Resources};
use serde_json::{Value, json};

#[path = "../../src/create.rs"]
#[expect(dead_code, reason = "the tests call only the module's checks")]
mod create;
#[path = "../../src/images.rs"]
#[expect(dead_code, reason = "the tests read no image's id")]
mod images;

use images::Batch;

fn check(lines: impl IntoIterator<Item = String>, expect: &Expect) {
    let lines: Vec<String> = lines.into_iter().collect();
    expect.assert_eq(&cut(&lines.join("\n")));
}

/// The image whose digest is `digit`, 64 times.
fn image(digit: char) -> Image {
    Image::try_from(format!("sha256:{}", String::from(digit).repeat(64))).unwrap()
}

/// `text`, with each digest of [`image`] cut to its first digit.
fn cut(text: &str) -> String {
    ('a'..='f').fold(text.to_owned(), |text, digit| {
        text.replace(&String::from(digit).repeat(64), &String::from(digit))
    })
}

#[test]
fn companions() {
    let limit = modal::POLICY.companions.unwrap();
    let held = |cpu_millis: u64, memory_mib: u64| {
        let resources = Resources {
            cpu_millis: NonZeroU64::new(cpu_millis).unwrap(),
            memory_bytes: MemoryBytes::try_from(NonZeroU64::new(memory_mib << 20).unwrap())
                .unwrap(),
        };
        let held = (limit.capacity)(resources);
        format!(
            "{cpu_millis}, {memory_mib} MiB: {}",
            (limit.explain)(resources, held)
        )
    };
    check(
        [
            held(500, 1024),
            held(512, 1024),
            held(8000, 1000),
            held(16_000, 128 << 10),
            held(16, 1024),
        ],
        &expect![[r#"
            500, 1024 MiB: a Modal sandbox holds 15 companions for needs of 500 thousandths of a CPU and 1 GiB
            512, 1024 MiB: a Modal sandbox holds 16 companions for needs of 512 thousandths of a CPU and 1 GiB
            8000, 1000 MiB: a Modal sandbox holds 31 companions for needs of 8000 thousandths of a CPU and 1000 MiB
            16000, 131072 MiB: a Modal sandbox holds at most 250 companions
            16, 1024 MiB: a Modal sandbox holds 0 companions for needs of 16 thousandths of a CPU and 1 GiB"#]],
    );
}

#[test]
fn batches() {
    let images = [image('b'), image('a'), image('b'), image('c')];
    let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
    let distinct: Vec<String> = Batch::of(&images)
        .distinct()
        .map(Image::to_string)
        .collect();
    let references = Batch::of(&images).references(ids(&["im-1", "im-2", "im-3"]));
    let references = references.unwrap();
    let references: Vec<&str> = references.iter().map(ImageRef::as_str).collect();
    let cases = [
        format!("imported once each: {}", distinct.join(" ")),
        format!("referenced: {}", references.join(" ")),
    ];
    check(
        cases,
        &expect![[r#"
        imported once each: sha256:a sha256:b sha256:c
        referenced: im-2@sha256:b im-1@sha256:a im-2@sha256:b im-3@sha256:c"#]],
    );
}

#[test]
fn assets_held() {
    let holds = modal::POLICY.asset_path.unwrap();
    let path = |path: &str| AssetPath::try_from(path.to_owned()).unwrap();
    assert!(holds(&path("/__modal")).is_err());
    assert!(holds(&path("/__modalities")).is_ok());
}

#[test]
fn cleanup_requires_the_recorded_environment() {
    let mut report = json!({
        "profile": "sim",
        "workspace": "team",
        "environment": {"name": "work", "id": "en-work"},
        "images": {"secret": null},
        "repository": "registry.example/pumpkin/roles",
        "dials_from": "192.0.2.1",
    });
    assert!(serde_json::from_value::<modal::Recorded>(report.clone()).is_ok());
    for malformed in [
        Value::Null,
        json!({"name":"work"}),
        json!({"id":"en-work"}),
        json!({"name":"work","id":""}),
        json!({"name":"","id":"en-work"}),
    ] {
        report["environment"] = malformed;
        assert!(serde_json::from_value::<modal::Recorded>(report.clone()).is_err());
    }
}
