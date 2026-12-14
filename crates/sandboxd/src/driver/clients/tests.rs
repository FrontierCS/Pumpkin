use std::collections::BTreeSet;
use std::io::Write as _;

use super::*;

#[derive(Default)]
struct Reader {
    now: Duration,
    control: Option<Control>,
    closed: BTreeSet<u64>,
    bytes: Vec<u8>,
    limit: usize,
    busy: bool,
    parked: BTreeSet<Source>,
}

impl Io for Reader {
    fn now(&self) -> Duration {
        self.now
    }
    fn accept(&mut self, _: Endpoint, _: u64) -> io::Result<bool> {
        if self.busy {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        Ok(true)
    }
    fn read(&mut self, _: Source, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(control) = self.control.take() {
            return (&mut *buf).write(&frame::encode(&control, &[])?);
        }
        (&mut *buf).write(b"GET / HTTP/1.1\r\n\r\n")
    }
    fn write(&mut self, _: Source, buf: &[u8]) -> io::Result<usize> {
        if self.limit == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.bytes.write(&buf[..self.limit.min(buf.len())])
    }
    fn interest(&mut self, source: Source, interest: Option<Interest>) -> io::Result<()> {
        if interest.is_some() {
            self.parked.remove(&source);
        } else {
            assert!(self.parked.insert(source));
        }
        Ok(())
    }
    fn finish(&mut self, _: u64) {}
    fn close(&mut self, id: u64) -> io::Result<()> {
        self.parked.remove(&Source::Client(id));
        assert!(self.closed.insert(id));
        Ok(())
    }
}

fn begin(clients: &mut Clients, io: &mut Reader, number: u32) -> io::Result<()> {
    clients.accept(io, Endpoint::Model)?;
    let id = u64::from(number) + 1;
    let mut output = Output::default();
    clients.ready(io, id, &mut output)?;
    clients.part(
        io,
        number,
        Part::Head {
            status: 200,
            headers: Vec::new(),
        },
    )?;
    io.limit = 1;
    clients.ready(io, id, &mut output)?;
    io.limit = 0;
    clients.ready(io, id, &mut output)?;
    Ok(())
}

const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";

#[test]
fn writers_still_hold_the_whole_front_part_after_gateway_end() -> io::Result<()> {
    let mut io = Reader::default();
    let mut clients = Clients::default();
    for number in 0..7 {
        begin(&mut clients, &mut io, number)?;
        for _ in 0..250 {
            clients.part(&mut io, number, Part::Data(vec![0]))?;
        }
        for _ in 0..3 {
            clients.part(&mut io, number, Part::Data(vec![0; 1 << 20]))?;
        }
        // Each one-byte chunk takes six bytes, a MiB has ten bytes of
        // framing and the last chunk uses five hex digits instead of six.
        let left = (1 << 20) - HEAD.len() - 250 * 6 - 3 * 10 - 9 - 5;
        clients.part(&mut io, number, Part::Data(vec![0; left]))?;
        clients.part(&mut io, number, Part::End { cut: false })?;
        assert!(
            clients
                .part(&mut io, number, Part::End { cut: false })
                .is_err()
        );
    }
    let mut total = 0;
    let mut parts = 0;
    for client in clients.connected.values() {
        let State::Model(stream) = &client.state else {
            panic!("lost a writer")
        };
        let held: usize = stream.parts.iter().map(|p| p.bytes.len()).sum();
        assert_eq!(stream.bytes, held);
        assert_eq!(held, 4 << 20);
        assert_eq!(stream.parts.len(), 256);
        total += held;
        parts += stream.parts.len();
    }
    assert_eq!(io.bytes, b"HHHHHHH");
    assert_eq!(total, 28 << 20);
    assert_eq!(parts, 1792);
    assert_eq!(clients.requests.len(), 7);
    io.now = Duration::from_secs(30);
    clients.expire(&mut io)?;
    assert_eq!(io.closed.len(), 7);
    assert!(clients.requests.is_empty() && clients.connected.is_empty());
    Ok(())
}

#[test]
fn either_limit_cuts_only_the_offending_writer_and_drains_to_end() -> io::Result<()> {
    let mut io = Reader::default();
    let mut clients = Clients::default();
    for number in 0..3 {
        begin(&mut clients, &mut io, number)?;
    }
    for _ in 0..255 {
        clients.part(&mut io, 0, Part::Data(vec![0]))?;
    }
    for _ in 0..3 {
        clients.part(&mut io, 1, Part::Data(vec![0; 1 << 20]))?;
    }
    let left = (1 << 20) - HEAD.len() - 3 * 10 - 9;
    clients.part(&mut io, 1, Part::Data(vec![0; left + 1]))?;
    assert_eq!(io.closed, BTreeSet::from([2]));
    clients.part(&mut io, 0, Part::Data(vec![0]))?;
    assert_eq!(io.closed, BTreeSet::from([1, 2]));
    assert_eq!(clients.requests.len(), 3);
    for number in 0..3 {
        clients.part(&mut io, number, Part::Data(b"abc".to_vec()))?;
        clients.part(&mut io, number, Part::End { cut: false })?;
    }
    assert_eq!(clients.requests.len(), 1);
    io.now = Duration::from_millis(1);
    clients.expire(&mut io)?;
    io.limit = 2;
    for _ in 0..64 {
        if clients.requests.is_empty() {
            break;
        }
        clients.ready(&mut io, 3, &mut Output::default())?;
    }
    assert!(clients.requests.is_empty());
    assert_eq!(
        io.bytes,
        [b"HH".as_slice(), HEAD, b"3\r\nabc\r\n0\r\n\r\n"].concat()
    );
    Ok(())
}

#[test]
fn repeated_spurious_wakes_do_not_spin_or_extend_the_stall() -> io::Result<()> {
    let mut clients = Clients::default();
    let mut io = Reader::default();
    begin(&mut clients, &mut io, 0)?;
    let mut wakes = 0;
    while let Some(at) = clients.deadline() {
        assert!(at > io.now);
        io.now = at;
        clients.expire(&mut io)?;
        clients.ready(&mut io, 1, &mut Output::default())?;
        wakes += 1;
        assert!(wakes < 700);
    }
    assert_eq!(io.now, Duration::from_secs(30));
    assert_eq!(io.closed, BTreeSet::from([1]));
    assert_eq!(clients.requests.len(), 1);
    clients.part(&mut io, 0, Part::End { cut: false })?;
    assert!(clients.requests.is_empty());
    Ok(())
}

#[test]
fn a_head_waits_for_success_while_the_other_stream_is_cut() -> io::Result<()> {
    let mut clients = Clients::default();
    let mut io = Reader::default();
    begin(&mut clients, &mut io, 0)?;
    let mut output = Output::default();
    clients.accept(&mut io, Endpoint::Model)?;
    let head = http::Input::default()
        .push(b"HEAD / HTTP/1.1\r\n\r\n")
        .ok()
        .flatten()
        .unwrap();
    clients.model(&mut io, 2, head, &mut output)?;
    clients.part(
        &mut io,
        1,
        Part::Head {
            status: 200,
            headers: vec![("Content-Length".into(), "3".into())],
        },
    )?;
    clients.part(&mut io, 1, Part::Data(b"abc".to_vec()))?;
    clients.part(&mut io, 0, Part::Data(b"def".to_vec()))?;
    clients.part(&mut io, 0, Part::End { cut: true })?;
    io.now = Duration::from_millis(100);
    clients.expire(&mut io)?;
    io.limit = usize::MAX;
    clients.ready(&mut io, 2, &mut output)?;
    clients.ready(&mut io, 1, &mut output)?;
    clients.ready(&mut io, 1, &mut output)?;
    assert_eq!(io.bytes, [HEAD, b"3\r\ndef\r\n"].concat());
    assert!(io.closed.is_empty());
    io.bytes.clear();
    io.now = Duration::from_secs(305);
    clients.expire(&mut io)?;
    assert_eq!(io.closed, BTreeSet::from([1]));
    clients.part(&mut io, 1, Part::End { cut: false })?;
    clients.ready(&mut io, 2, &mut output)?;
    assert_eq!(io.bytes, b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
    Ok(())
}

#[test]
fn an_exhausted_listener_retries_without_stopping_other_clients() -> io::Result<()> {
    let mut clients = Clients::default();
    let mut io = Reader::default();
    begin(&mut clients, &mut io, 0)?;
    let control = Source::Listen(Endpoint::Control);
    io.busy = true;
    clients.accept(&mut io, Endpoint::Control)?;
    assert!(io.parked.contains(&control));
    io.busy = false;
    io.now = clients.deadline().unwrap();
    clients.expire(&mut io)?;
    io.limit = usize::MAX;
    clients.ready(&mut io, 1, &mut Output::default())?;
    assert_eq!(io.bytes, HEAD);
    assert!(io.parked.contains(&control));
    io.now = clients.deadline().unwrap();
    clients.expire(&mut io)?;
    assert!(!io.parked.contains(&control));
    clients.accept(&mut io, Endpoint::Control)?;
    assert_eq!(clients.connected.len(), 2);
    Ok(())
}

#[test]
fn full_results_leave_room_for_other_calls() -> io::Result<()> {
    use schema::sandbox::op::{JobState, OpCall, OpReply, Remaining, StatusReply};
    use schema::sandbox::{ToSandbox, encode_reply};

    let mut io = Reader::default();
    let mut clients = Clients::default();
    let quotes = (MAX_BODY_BYTES - r#"{"text":"x"}"#.len()) / 2;
    let text = format!("{}x", "\"".repeat(quotes));
    let reply = OpReply::Status(StatusReply {
        job: 7,
        state: JobState::Completed {
            returned: [("text".into(), text.into())].into_iter().collect(),
            model_requests_over_budget: None,
        },
        remaining: Remaining {
            calls: None,
            seconds: None,
        },
    });
    let frame = encode_reply(0, reply.clone())?;
    let Some((ToSandbox::OpReply { reply: wire, .. }, body)) = frame::read(&mut &frame[..])? else {
        panic!("missing op reply")
    };
    assert_eq!(body.len(), MAX_BODY_BYTES);
    for id in 1..=10 {
        clients.accept(&mut io, Endpoint::Control)?;
        io.control = Some(Control::Wait { job: 7 });
        clients.ready(&mut io, id, &mut Output::default())?;
    }
    for id in 1..=8 {
        assert_eq!(clients.turns.take().unwrap().client, id);
        clients.turns.sent(id);
        clients.reply(&mut io, clients.turns.number(), wire.clone(), &body)?;
    }
    io.limit = 1;
    clients.ready(&mut io, 1, &mut Output::default())?;
    assert!(!clients.call_ready());
    clients.accept(&mut io, Endpoint::Control)?;
    io.control = Some(Control::Op(OpCall::Ops));
    clients.ready(&mut io, 11, &mut Output::default())?;
    assert_eq!(clients.turns.take().unwrap().client, 11);
    clients.turns.sent(11);
    clients.reply(
        &mut io,
        clients.turns.number(),
        WireReply::refused("closed".into()),
        &[],
    )?;
    io.limit = usize::MAX;
    clients.ready(&mut io, 1, &mut Output::default())?;
    assert_eq!(
        crate::control::read_reply(&mut io.bytes.as_slice())?,
        Some(Ok(reply))
    );
    assert_eq!(clients.turns.take().unwrap().client, 9);
    clients.turns.sent(9);
    clients.close(&mut io, 9)?;
    clients.reply(&mut io, clients.turns.number(), wire, &body)?;
    assert_eq!(clients.turns.take().unwrap().client, 10);
    Ok(())
}
