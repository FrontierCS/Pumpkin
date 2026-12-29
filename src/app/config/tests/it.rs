use std::fs;
use std::path::Path;

use test_support::TestDir;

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
