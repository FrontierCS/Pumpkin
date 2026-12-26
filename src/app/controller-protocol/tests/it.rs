use std::collections::BTreeMap;

use config::{ClientPartKind, Sent};
use controller_protocol::link::{self, CancelRequest, JobStart, ReapRequest, StartRequest};
use provider::RunTag;
use schema::ir::Sha256Digest;
use serde_json::json;

const CREDENTIALS: &[u8] = b"[alice]\ntoken_id = \"ak-1\"\n";

#[test]
fn a_start_holds_its_keys_and_credentials_before_its_job() {
    let mut body = b"key-akey-bb".to_vec();
    let credentials = BTreeMap::from([(ClientPartKind::Modal, CREDENTIALS.to_vec())]);
    let credential_bytes = link::append_credentials(credentials, &mut body);
    let parts = json!({ "modal": { "profile": "alice", "classes": {} } });
    let sent: Sent =
        serde_json::from_value(json!({ "controller": "alice", "parts": parts })).unwrap();
    let digest = Sha256Digest::from([0; 32]);
    let job = JobStart {
        id: RunTag::try_from("20261219-120000-0a000001".to_owned()).unwrap(),
        project: "tasks".to_owned(),
        operator_args: vec!["/tasks/task.star".to_owned()],
        tree: digest.clone(),
        install: digest,
        words: vec!["--".to_owned(), "task.star".to_owned()],
        sent,
        key_bytes: vec![5, 6],
        credential_bytes,
    };
    let request = StartRequest::encode(&job, &mut body).unwrap();
    let (job, secrets) = request.decode(&body).unwrap();
    assert_eq!(job.words, ["--", "task.star"]);
    assert_eq!(secrets.keys, [&b"key-a"[..], &b"key-bb"[..]]);
    let modal = BTreeMap::from([(ClientPartKind::Modal, CREDENTIALS)]);
    assert_eq!(secrets.credentials, modal);
}

#[test]
fn a_cancel_and_a_reap_hold_their_credentials() {
    let credential_bytes = BTreeMap::from([(ClientPartKind::Modal, CREDENTIALS.len())]);
    let cancel = CancelRequest {
        id: RunTag::try_from("20261219-120000-0a000001".to_owned()).unwrap(),
        any_member: false,
        credential_bytes: credential_bytes.clone(),
    };
    let reap = ReapRequest { credential_bytes };
    let modal = BTreeMap::from([(ClientPartKind::Modal, CREDENTIALS)]);
    assert_eq!(cancel.credentials(CREDENTIALS).unwrap(), modal);
    assert_eq!(reap.credentials(CREDENTIALS).unwrap(), modal);
}
