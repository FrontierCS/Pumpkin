use controller_protocol::link::{self, JobStart, ProviderFile, StartRequest};
use provider::RunTag;
use schema::ir::{Name, Sha256Digest};
use serde_json::json;

#[test]
fn a_start_holds_its_files_before_its_job() {
    let mut body = b"key-alogin".to_vec();
    let digest = Sha256Digest::from([0; 32]);
    let job = JobStart {
        id: RunTag::try_from("20261219-120000-0a000001".to_owned()).unwrap(),
        project: "tasks".to_owned(),
        operator_args: vec!["/home/alice/tasks/task.star".to_owned()],
        tree: digest.clone(),
        install: digest,
        words: vec!["--".to_owned(), "task.star".to_owned()],
        sent: serde_json::from_value(json!({ "controller": "alice" })).unwrap(),
        file_bytes: vec![Some(5), None, Some(5)],
    };
    let request = StartRequest::encode(&job, &mut body).unwrap();
    let (job, files) = request.decode(&body).unwrap();
    assert_eq!(job.words, ["--", "task.star"]);
    assert_eq!(files, [Some(&b"key-a"[..]), None, Some(&b"login"[..])]);
}

#[test]
fn a_reap_gives_each_provider_its_own_files() {
    let name = |name: &str| Name::try_from(name.to_owned()).unwrap();
    let named = |provider, bytes| ProviderFile {
        provider: name(provider),
        setting: name("login"),
        bytes,
    };
    let sent = [named("zeta", 2), named("alpha", 3)];
    let files = link::provider_files(&sent, b"zzaaa").unwrap();
    assert_eq!(files[&(name("zeta"), name("login"))], b"zz");
    assert_eq!(files[&(name("alpha"), name("login"))], b"aaa");
    assert!(link::provider_files(&sent, b"zzaaaa").is_err());
}
