use std::io::{self, Write};
use std::ops::ControlFlow;

use controller_link::follow::{self, Finished, Follower, Message, Output};
use controller_link::stream::{self, Unanswered};
use schema::frame;
use serde_json::json;

#[derive(Default)]
struct Client {
    follower: Follower,
    log: Vec<u8>,
    milestones: Vec<String>,
    lines: usize,
    progress: usize,
}

impl Client {
    fn request(&mut self, offset: u64, replay: bool) {
        let requested = self.follower.request(|from, after_cut| {
            assert_eq!(
                (from, after_cut),
                (offset, replay),
                "the follower asks for the offset and replay that the client expects"
            );
            Ok(())
        });
        assert!(requested.is_ok(), "{requested:?}");
    }

    fn read(&mut self, mut input: &[u8]) -> Result<Result<Finished, String>, Unanswered> {
        loop {
            let step = self.follower.read(
                &mut input,
                |output| match output {
                    Output::Logged(bytes) => self.log.extend_from_slice(bytes),
                    Output::Said(message) => self.milestones.push(message.to_owned()),
                    Output::EndLine => self.lines += 1,
                },
                &mut || self.progress += 1,
            )?;
            if let ControlFlow::Break(answer) = step {
                assert_eq!(
                    input, b"",
                    "the follower reads all of its input before it answers"
                );
                return Ok(answer);
            }
        }
    }
}

#[test]
fn only_whole_messages_advance_the_next_request() -> io::Result<()> {
    const LOG: &[u8] = b"line\0\xff";
    const MILESTONE: &str = "été";
    fn send(output: &mut impl Write) -> io::Result<()> {
        follow::write(output, Message::Logged(LOG))?;
        follow::write(output, Message::Said(MILESTONE))?;
        let writer = Some("old".to_owned());
        follow::write(output, Message::Ran { writer })
    }
    let mut wire = Vec::new();
    send(&mut wire)?;
    let logged = frame::encode(&json!({"type": "logged"}), LOG)?.len();
    let head = json!({"type": "said", "body_bytes": MILESTONE.len()});
    let header = logged + frame::encode(&head, &[])?.len();
    let said = header + frame::encode(&(), MILESTONE.as_bytes())?.len();
    for cut in 0..wire.len() {
        let mut sent = vec![0; cut];
        let error = send(&mut sent.as_mut_slice()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(sent, wire[..cut]);
        let mut client = Client::default();
        client.request(0, false);
        assert!(matches!(client.read(&sent), Err(Unanswered::Unreached(_))));
        let offset = if cut >= logged { LOG.len() } else { 0 };
        assert_eq!(client.log, LOG[..offset]);
        assert_eq!(client.lines, usize::from(cut >= header));
        assert_eq!(client.milestones.len(), usize::from(cut >= said));
        assert_eq!(
            client.progress,
            usize::from(cut >= logged) + usize::from(cut >= said)
        );
        client.request(offset as u64, true);
        let resume = if offset == 0 { 0 } else { logged };
        let end = client.read(&wire[resume..]).unwrap().unwrap();
        assert!(matches!(end, Finished::Ran { writer: Some(name) } if name == "old"));
        assert_eq!(client.log, LOG);
        assert_eq!(client.milestones, [MILESTONE]);
        assert_eq!(client.progress, 2);
    }
    Ok(())
}

#[test]
fn an_empty_log_is_rejected_before_sending_its_head() {
    let mut wire = Vec::new();
    let error = follow::write(&mut wire, Message::Logged(&[])).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(wire, b"");
}

#[test]
fn a_failed_send_does_not_request_replay() -> io::Result<()> {
    let mut client = Client::default();
    let failed = client
        .follower
        .request::<()>(|_, _| Err(Unanswered::Unreached("closed".to_owned())));
    assert!(matches!(failed, Err(Unanswered::Unreached(_))));
    client.request(0, false);
    let mut wire = Vec::new();
    let message = "x".repeat(frame::MAX_BODY_BYTES + 1);
    follow::write(&mut wire, Message::Said(&message))?;
    follow::write(&mut wire, Message::Unstarted)?;
    let end = client.read(&wire).unwrap().unwrap();
    assert!(matches!(end, Finished::Unstarted));
    assert_eq!(client.milestones, [message]);
    assert_eq!(client.progress, 1);
    Ok(())
}

#[test]
fn refusal_ends_the_stream_but_malformed_frames_fail() -> io::Result<()> {
    let refused = json!({"type": "refused", "message": "missing"});
    let mut client = Client::default();
    let end = client.read(&frame::encode(&refused, &[])?).unwrap();
    assert!(matches!(end, Err(message) if message == "missing"));
    let said = frame::encode(&json!({"type": "said", "body_bytes": 1}), &[])?;
    let part = |bytes: &[u8]| {
        let mut wire = said.clone();
        frame::write(&mut wire, &(), bytes).unwrap();
        wire
    };
    for wire in [
        frame::encode(&refused, b"x")?,
        frame::encode(&json!({"type": "jobs"}), &[])?,
        frame::encode(&json!({"type": "logged"}), &[])?,
        frame::encode(&json!({"type": "ran", "writer": null}), b"x")?,
        frame::encode(&json!({"type": "said", "body_bytes": u64::MAX}), &[])?,
        part(&[]),
        part(b"xx"),
        part(&[0xff]),
    ] {
        let mut client = Client::default();
        assert!(matches!(client.read(&wire), Err(Unanswered::Failed(_))));
        assert_eq!(client.log, b"");
        assert_eq!(client.milestones, Vec::<String>::new());
        assert_eq!(client.progress, 0);
    }
    Ok(())
}

#[test]
fn a_head_has_no_body_and_only_eof_is_a_cut() -> io::Result<()> {
    struct Broken;
    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::ConnectionReset.into())
        }
    }
    let head = frame::encode(&(), &[])?;
    let extra = frame::encode(&(), b"x")?;
    assert!(matches!(stream::head(&mut &head[..], "hello"), Ok(())));
    assert!(matches!(
        stream::head::<()>(&mut &head[..1], "hello"),
        Err(Unanswered::Unreached(_))
    ));
    for error in [
        stream::head::<()>(&mut &extra[..], "hello"),
        stream::head::<()>(&mut Broken, "hello"),
    ] {
        assert!(matches!(error, Err(Unanswered::Failed(_))));
    }
    Ok(())
}
