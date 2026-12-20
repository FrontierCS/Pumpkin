use std::collections::BTreeMap;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use config::{ClientPartKind, ClientParts};
use expect_test::expect;
use test_support::TestDir;

const SETTINGS: &str = r#"
[registries.aws]
address = "123456789012.dkr.ecr.us-west-1.amazonaws.com"

[registries.modal_only]
address = "210987654321.dkr.ecr.us-west-1.amazonaws.com"

[providers.cpus.ec2]
images = { registry = "aws", roles = "pumpkin/roles", sandboxd = "pumpkin/sandboxd" }

[providers.gpus.modal]
profile = "controller"
images = { registry = "modal_only", repository = "pumpkin/roles" }
"#;

#[test]
fn brought_parts_complete_their_kinds_providers() {
    let class = "{ cpu_millis = 8000, memory_bytes = 68719476736, startup_seconds = 1800 }";
    let parts: ClientParts = toml::from_str(&format!(
        "[modal]\nprofile = \"alice\"\nclasses.cpu = {class}\n"
    ))
    .unwrap();
    let path = PathBuf::from("/run/user/1000/pumpkin/job/modal.credentials");
    let credentials = BTreeMap::from([(ClientPartKind::Modal, path)]);
    let mut tables: toml::Table = toml::from_str(SETTINGS).unwrap();
    let public_ipv4 = Ok(Ipv4Addr::new(203, 0, 113, 7));
    (parts.complete(&mut tables, &credentials, &public_ipv4, "the settings")).unwrap();
    expect![[r#"
        [providers.cpus.ec2.images]
        registry = "aws"
        roles = "pumpkin/roles"
        sandboxd = "pumpkin/sandboxd"

        [providers.gpus.modal]
        config = "/run/user/1000/pumpkin/job/modal.credentials"
        dials_from = "203.0.113.7"
        profile = "alice"

        [providers.gpus.modal.classes.cpu]
        cpu_millis = 8000
        memory_bytes = 68719476736
        startup_seconds = 1800

        [providers.gpus.modal.images]
        registry = "modal_only"
        repository = "pumpkin/roles"

        [registries.aws]
        address = "123456789012.dkr.ecr.us-west-1.amazonaws.com"

        [registries.modal_only]
        address = "210987654321.dkr.ecr.us-west-1.amazonaws.com"
    "#]]
    .assert_eq(&toml::to_string(&tables).unwrap());
}

#[test]
fn kinds_not_brought_go_with_the_registries_only_they_use() {
    let mut tables: toml::Table = toml::from_str(SETTINGS).unwrap();
    let public_ipv4 = Err("unread".to_owned());
    let parts = ClientParts::default();
    (parts.complete(&mut tables, &BTreeMap::new(), &public_ipv4, "the settings")).unwrap();
    expect![[r#"
        [providers.cpus.ec2.images]
        registry = "aws"
        roles = "pumpkin/roles"
        sandboxd = "pumpkin/sandboxd"

        [registries.aws]
        address = "123456789012.dkr.ecr.us-west-1.amazonaws.com"
    "#]]
    .assert_eq(&toml::to_string(&tables).unwrap());
}

#[test]
fn guides_examples_parse() {
    let guide = include_str!("../../../../docs/configuration.md");
    let examples: Vec<&str> = (guide.split("```toml\n").skip(1))
        .map(|example| example.split("```").next().unwrap())
        .collect();
    let [machine, client] = examples.as_slice() else {
        panic!(
            "the guide gives {} examples, not a machine's and a client's",
            examples.len()
        );
    };
    config::parse(Path::new("pumpkin.toml"), machine).unwrap();
    let scratch = TestDir::new();
    let path = scratch.path().join("pumpkin.toml");
    fs::write(&path, client).unwrap();
    for name in ["alice", "lab"] {
        let name = config::controller::Name::try_from(name.to_owned()).unwrap();
        let path = path.to_str().unwrap();
        assert!(config::client(Some(path), Some(&name)).is_ok_and(|client| client.is_some()));
    }
}
