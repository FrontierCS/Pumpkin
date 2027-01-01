use std::fs;
use std::path::{Path, PathBuf};

use config::Sent;
use test_support::TestDir;

const SENT: &str = r#"
controller = "lab"

[upstreams.gpus]
url = "https://api.example/v1"
key_file = "/home/alice/key"
models = []

[providers.gpus.program]
program = "/home/alice/cloud"
images = { registry = "team", repository = "pumpkin/roles" }
files = { login = "/home/alice/login" }
classes.small = { cpu_millis = 1000, memory_bytes = 1073741824, startup_seconds = 60 }
"#;

/// Or a program could be given another file, such as a model's key.
#[test]
fn a_provider_that_a_client_brings_reads_its_own_files() {
    let mut sent: Sent = toml::from_str(SENT).unwrap();
    let files: Vec<_> = (sent.files())
        .map(|(name, path)| (name, path.clone()))
        .collect();
    let file = |name: &str, path: &str| (name.to_owned(), PathBuf::from(path));
    let expected = [
        file("gpus.key", "/home/alice/key"),
        file("gpus.program/cloud", "/home/alice/cloud"),
        file("gpus.login.file", "/home/alice/login"),
    ];
    assert_eq!(files, expected);
    let mut tables = toml::Table::new();
    let job = Path::new("/run/job");
    (sent.clone().complete(&mut tables, "the settings", job)).unwrap();
    let program = &tables["providers"]["gpus"]["program"];
    assert_eq!(
        program["program"].as_str(),
        Some("/run/job/gpus.program/cloud")
    );
    let login = &program["files"]["login"];
    assert_eq!(login.as_str(), Some("/run/job/gpus.login.file"));
    tables.remove("upstreams");
    let twice = sent.complete(&mut tables, "the settings", job);
    assert!(twice.unwrap_err().contains("another name"));
}

/// Or a class could give a create another login than its delete gets.
#[test]
fn a_setting_that_is_a_file_too_is_refused() {
    let tables = "buildkit.host = \"unix:///buildkitd.sock\"\n\
                  registries.team.address = \"registry.example\"";
    let machine = SENT.replace("controller = \"lab\"", tables);
    let read = |text: &str| config::parse(Path::new("/pumpkin.toml"), text).map(drop);
    read(&machine).unwrap();
    let login = "settings.login = \"/home/alice/other\"";
    for twice in [
        machine.replace("images = ", &format!("{login}\nimages = ")),
        machine.replace("small = { ", &format!("small = {{ {login}, ")),
    ] {
        assert!(read(&twice).unwrap_err().contains("`login`"));
    }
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
    for name in ["lab", "desk"] {
        let name = config::controller::Name::try_from(name.to_owned()).unwrap();
        let path = path.to_str().unwrap();
        assert!(config::client(Some(path), Some(&name)).is_ok_and(|client| client.is_some()));
    }
}
