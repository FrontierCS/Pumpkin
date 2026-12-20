use std::cell::RefCell;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::time::Duration;

use schema::ir::{Api, ModelName};
use test_support::HUNG;
use ureq::unversioned::transport::NextTimeout;

use super::read::ReadWait;
use super::{Admission, Answer as Told, BodyStep, Cut, ReadIdle, ResponseBody, Route};
use crate::{Apart, Headers, Keep};

#[derive(Default)]
struct Kept {
    response: RefCell<Vec<u8>>,
}

impl Keep for Kept {
    fn dropped_headers(&self, _: &[String]) {}
    fn request(&self, _: &[u8], _: Option<Apart>) {}
    fn response(&self, bytes: &[u8]) {
        self.response.borrow_mut().extend_from_slice(bytes);
    }
    fn first_output(&self) {}
}

fn response(idle: ReadIdle, by: Duration) -> ResponseBody {
    let name = ModelName::try_from("model".to_owned()).unwrap();
    let route = Route::new(
        Api::Responses,
        BTreeMap::from([(name.clone(), name)]),
        &Headers::default(),
    );
    let request = gateway::ModelRequest {
        method: "POST".into(),
        path: "/responses".into(),
        headers: Vec::new(),
        body: br#"{"model":"model","stream":true,"store":false,"input":[]}"#.to_vec(),
    };
    let closed = route.prepare(&request, Admission::Open).unwrap();
    ResponseBody::new(&closed, 200, None, idle, by)
}

#[test]
fn a_cancelled_stream_keeps_usage_already_read() {
    let mut stream = response(ReadIdle::default(), HUNG);
    let kept = Kept::default();
    let usage = b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":5}}}\n\n";
    let BodyStep::End(end) = stream.received(
        || Duration::ZERO,
        || !kept.response.borrow().is_empty(),
        Ok(usage),
        &kept,
    ) else {
        panic!("the route delivered data after shutdown");
    };
    assert_eq!(kept.response.into_inner(), usage);
    let answer = stream.finish(end);
    assert!(
        matches!(answer, Told::Cut { reason: Cut::Cancelled, usage: Some(used), .. }
        if used.input_tokens == 12 && used.output_tokens == 5),
        "{answer:?}"
    );
}

#[test]
fn quiet_read_deadlines() {
    let s = Duration::from_secs;

    let default = ReadIdle::default();
    let long = ReadIdle(NonZeroU32::new(600).unwrap());
    let run = |idle, deadline, arrival, cancelled| {
        let mut body = response(idle, s(deadline));
        let kept = Kept::default();
        let gap = ReadWait::new(
            s(4),
            NextTimeout {
                after: s(deadline - 4).into(),
                per_read: Some(idle.duration().into()),
                ..Default::default()
            },
        );
        let now = s(arrival);
        let read = gap.check(now).map(|()| b"final".as_slice());
        let mut delivered = Vec::new();
        let end = match body.received(|| now, || cancelled, read, &kept) {
            BodyStep::End(end) => end,
            BodyStep::Deliver(bytes) => {
                delivered.extend_from_slice(bytes);
                let BodyStep::End(end) = body.received(|| now, || cancelled, Ok(&[]), &kept) else {
                    panic!("an empty read should finish the response");
                };
                end
            }
            BodyStep::Wait => panic!("read made no progress"),
        };
        assert_eq!(kept.response.into_inner(), delivered);
        (delivered, body.finish(end))
    };
    for (idle, at) in [(long, 305), (default, 303)] {
        let (bytes, answer) = run(idle, 1000, at, false);
        assert_eq!(bytes, b"final");
        assert!(
            matches!(answer, Told::Forwarded { status: 200, .. }),
            "{answer:?}"
        );
    }
    for (idle, deadline, arrival, cancelled, expected) in [
        (
            default,
            1000,
            304,
            false,
            Cut::IdleRead { seconds: default.0 },
        ),
        (default, 304, 304, false, Cut::Deadline),
        (long, 300, 305, false, Cut::Deadline),
        (default, 304, 304, true, Cut::Cancelled),
    ] {
        let (bytes, answer) = run(idle, deadline, arrival, cancelled);
        assert_eq!(bytes, b"");
        assert!(
            matches!(answer, Told::Cut { reason, .. } if reason == expected),
            "{answer:?}"
        );
    }
}
