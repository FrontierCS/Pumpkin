use controller_protocol::link::{JobStart, StartRequest};
use provider::RunTag;
use schema::ir::Sha256Digest;
use serde_json::json;

#[test]
fn a_start_holds_its_keys_before_its_job() {
    let mut body = b"key-akey-bb".to_vec();
    let digest = Sha256Digest::from([0; 32]);
    let job = JobStart {
        id: RunTag::try_from("20261219-120000-0a000001".to_owned()).unwrap(),
        project: "tasks".to_owned(),
        operator_args: vec!["/home/alice/tasks/task.star".to_owned()],
        tree: digest.clone(),
        install: digest,
        words: vec!["--".to_owned(), "task.star".to_owned()],
        sent: serde_json::from_value(json!({ "controller": "alice" })).unwrap(),
        key_bytes: vec![5, 6],
    };
    let request = StartRequest::encode(&job, &mut body).unwrap();
    let (job, keys) = request.decode(&body).unwrap();
    assert_eq!(job.words, ["--", "task.star"]);
    assert_eq!(keys, [&b"key-a"[..], &b"key-bb"[..]]);
}
