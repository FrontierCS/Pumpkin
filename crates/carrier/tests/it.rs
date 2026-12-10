//! Each carrier's gateway half, against fakes of the sandbox's half: a fake that dials a socket of
//! its own, fakes that dial the private listener and present what they choose, fakes that listen
//! behind the stand-in TLS edge, and companions that serve TLS of their own behind a stand-in relay
//! there, which carries them or doesn't. A meeting that is stopped takes no connection. A fake that
//! a meeting admits says who it is on the connection, so the gateway's end shows which it took.
//! Each sandbox's half meets its gateway half once, as `sandboxd`'s tests meet them all.
#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use carrier::attested::{GatewayAddress, Listener, Unattested};
use carrier::socket::Sockets;
use carrier::tunnel::{Dialer, Unreached};
use carrier::{Carried, Pending, Wait};
use expect_test::{Expect, expect};
use schema::frame;
use schema::ir::{CompanionName, Name};
use schema::sandbox::{
    Admission, Attestation, Endpoint, HELLO_TIMEOUT, Listening, PROTOCOL_VERSION, PrivateDial,
    REGISTRATION_GRANT_BYTES, RegistrationGrant, Relayed, SOCKET_NAME, SocketDial, TlsIdentity,
    read_presentation, read_route,
};
use serde_json::{Value, json};
use stdx::Deadline;
use test_support::{HUNG, TestDir, edge, relayed};

// How long a fake waits before it presents, where a case has it come late, as over a slow link.
const PAUSE: Duration = Duration::from_millis(30);

// How long the private listener of a peer that stays silent gives it to present, which is that
// peer's only outcome.
const PRESENTS_WITHIN: Duration = Duration::from_millis(50);

// The most presentations the listener reads at once: `crowd` holds that many silent, and `turns`
// sends one more than that, each once the one before has been answered.
const PRESENTING_AT_ONCE: usize = 100;

// The deadline of a meeting whose peer stalls, and so the bound of each of its dials. A dial that
// ends before the stall is made again. It holds a whole TLS handshake on the real clock. One takes
// a few milliseconds on loopback, so 250 ms leaves a loaded host its margin.
const STALL_BOUND: Duration = Duration::from_millis(250);

fn check(scenario: impl FnOnce(&Path) -> Vec<String>, expect: &Expect) {
    let dir = TestDir::new();
    let lines = scenario(dir.path());
    // The protocol's version, which a change to the protocol moves, and the next one.
    let text = (lines.join("\n"))
        .replace(
            &format!("protocol {}: expected", PROTOCOL_VERSION + 1),
            "protocol <later version>: expected",
        )
        .replace(
            &format!("expected {PROTOCOL_VERSION}, as"),
            "expected <version>, as",
        )
        .replace(
            &format!("protocol {PROTOCOL_VERSION}'s form"),
            "protocol <version>'s form",
        );
    expect.assert_eq(&text);
}

/// What became of `meeting`, given until `left` says no time is left, and stopped once `stopped`
/// says so: the line that the peer it met says first, or why it met none.
fn met(
    meeting: Box<dyn Pending>,
    left: impl Fn() -> Option<Duration>,
    stopped: impl Fn() -> bool,
) -> String {
    let met = meeting.connect(Wait {
        left: &left,
        stopped: &stopped,
    });
    match met {
        Ok(carried) => format!("met {}", said(&carried)),
        Err(error) => format!("{:?}: {error}", error.kind()),
    }
}

/// [`met`] by `deadline`, with nothing to stop it.
fn met_by(meeting: Box<dyn Pending>, deadline: Deadline) -> String {
    met(meeting, move || deadline.remaining(), || false)
}

/// [`met`] with a deadline that passes once the first dial has failed: the time left is asked once
/// before each dial, and once in each wait to dial again.
fn met_once(meeting: Box<dyn Pending>) -> String {
    let asked = Cell::new(0);
    met(
        meeting,
        || {
            asked.set(asked.get() + 1);
            (asked.get() == 1).then_some(HUNG)
        },
        || false,
    )
}

/// The first line that `carried`'s peer says, read within `HUNG`.
fn said(carried: &Carried) -> String {
    carried.set_nonblocking(false).unwrap();
    let mut line = String::new();
    BufReader::new(carried).read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

fn hung() -> Deadline {
    Deadline::after(HUNG)
}

fn name(name: &str) -> Name {
    Name::try_from(name.to_owned()).unwrap()
}

#[test]
fn sockets() {
    check(
        |dir| {
            let run = dir.join("sockets");
            let sockets = Sockets::create(run.clone()).unwrap();
            let (SocketDial { dir: sandbox }, meeting) = sockets.issue(&name("sandbox")).unwrap();
            let socket = sandbox.join(SOCKET_NAME);
            let mut lines: Vec<String> = [&run, &sandbox, &socket]
                .map(|path| {
                    let mode = fs::metadata(path).unwrap().permissions().mode() & 0o7777;
                    let path = path.strip_prefix(dir).unwrap().display();
                    format!("{path}: {mode:o}")
                })
                .into();
            let mut dialed = carrier::socket::dial(&socket).unwrap();
            writeln!(dialed, "I am the sandbox").unwrap();
            lines.push(format!("a dial: {}", met_by(meeting, hung())));
            let second = carrier::socket::dial(&socket)
                .map(drop)
                .map_err(|e| e.kind());
            lines.push(format!("a second dial: {second:?}"));
            let (_, waiting) = sockets.issue(&name("stopped")).unwrap();
            lines.push(format!("stopped: {}", met(waiting, || Some(HUNG), || true)));
            let (_, late) = sockets.issue(&name("late")).unwrap();
            lines.push(format!(
                "by a passed deadline: {}",
                met(late, || None, || false)
            ));
            lines
                .into_iter()
                .map(|line| line.replace(&dir.display().to_string(), "<dir>"))
                .collect()
        },
        &expect![[r#"
            sockets: 700
            sockets/sandbox: 711
            sockets/sandbox/s: 666
            a dial: met I am the sandbox
            a second dial: Err(NotFound)
            stopped: Other: the meeting was stopped before a sandbox connected to <dir>/sockets/stopped/s: expected its sandbox to connect before the stop
            by a passed deadline: TimedOut: no sandbox connected to <dir>/sockets/late/s by the deadline: expected its sandbox to connect while the deadline lasts"#]],
    );
}

fn listen(presents_within: Duration) -> (Listener, SocketAddr) {
    let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let address = GatewayAddress::try_from(loopback).unwrap();
    let listener = Listener::bind(&address, presents_within).unwrap();
    let (PrivateDial { gateway }, _) = listener.issue(hung());
    (listener, gateway)
}

fn dial(address: SocketAddr) -> TcpStream {
    let connection = TcpStream::connect(address).unwrap();
    connection.set_read_timeout(Some(HUNG)).unwrap();
    connection
}

fn answered(connection: &mut TcpStream) -> String {
    match frame::read::<Value>(connection) {
        Ok(Some((answer, _))) => answer.to_string(),
        Ok(None) => "none".to_owned(),
        Err(error) => format!("{:?}: {error}", error.kind()),
    }
}

// A presentation's message and body.
type Said = (Value, Vec<u8>);

fn attesting(attestation: &str) -> Said {
    let version = json!({ "version": PROTOCOL_VERSION });
    (version, attestation.as_bytes().to_vec())
}

fn present(address: SocketAddr, (message, body): &Said) -> String {
    let mut connection = dial(address);
    frame::write(&mut connection, message, body).unwrap();
    answered(&mut connection)
}

fn issue(listener: &Listener, address: SocketAddr, by: Deadline) -> Unattested {
    let (PrivateDial { gateway }, unattested) = listener.issue(by);
    assert_eq!(gateway, address, "the address the dial names");
    unattested
}

/// The meeting whose check admits `attestation` from `from` alone, and says which it refuses for:
/// another attestation, or another address.
fn admitting(
    unattested: Unattested,
    attestation: &'static str,
    from: Ipv4Addr,
) -> Box<dyn Pending> {
    unattested.admitting(move |presented, peer| {
        if presented.bytes() != attestation.as_bytes() {
            return Err("it attests another sandbox".to_owned());
        }
        if peer != IpAddr::V4(from) {
            return Err(format!("it comes from {peer}, where its sandbox isn't"));
        }
        Ok(())
    })
}

/// A meeting whose check admits `attestation` from the loopback, where each fake comes from.
fn admitted(
    listener: &Listener,
    address: SocketAddr,
    attestation: &'static str,
) -> Box<dyn Pending> {
    admitting(
        issue(listener, address, hung()),
        attestation,
        Ipv4Addr::LOCALHOST,
    )
}

/// A fake sandbox, which presents `said` after `pause`, tells `said` what it heard, by its name,
/// and, admitted, says who it is and waits for the gateway to end the connection.
fn sandbox(
    address: SocketAddr,
    (message, body): Said,
    pause: Duration,
    (said, name): (Sender<String>, &'static str),
) -> JoinHandle<()> {
    thread::spawn(move || {
        thread::sleep(pause);
        let mut connection = dial(address);
        frame::write(&mut connection, &message, &body).unwrap();
        let answer = answered(&mut connection);
        said.send(format!("{name}: {answer}")).unwrap();
        if answer != r#"{"type":"admitted"}"# {
            return;
        }
        writeln!(connection, "I am {name}").unwrap();
        let _ = connection.read(&mut [0]);
    })
}

fn twice(address: SocketAddr, said: &Sender<String>, name: &'static str) -> [JoinHandle<()>; 2] {
    [(); 2].map(|()| {
        sandbox(
            address,
            attesting(name),
            Duration::ZERO,
            (said.clone(), name),
        )
    })
}

fn refusals(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let late = admitted(listener, address, "late");
    let waited = met(late, || None, || false);
    drop(admitted(listener, address, "dropped"));
    let unspent = issue(listener, address, hung());
    let elsewhere = admitting(unspent, "elsewhere", Ipv4Addr::new(192, 0, 2, 1));
    // Its check never comes, and no presentation waits for it, as its deadline has passed.
    let _expired = issue(listener, address, Deadline::after(Duration::ZERO));
    let version = |version| json!({ "version": version });
    let presentations = [
        ("no attestation", (version(PROTOCOL_VERSION), Vec::new())),
        (
            "a later version",
            (version(PROTOCOL_VERSION + 1), b"late".to_vec()),
        ),
        (
            "a field this version lacks",
            (
                json!({ "version": PROTOCOL_VERSION, "later": true }),
                b"late".to_vec(),
            ),
        ),
        ("an attestation that no check admits", attesting("foreign")),
        (
            "an attestation from where its check admits none",
            attesting("elsewhere"),
        ),
    ];
    let mut lines: Vec<String> = (presentations.iter())
        .map(|(name, said)| format!("{name}: {}", present(address, said)))
        .collect();
    // Its meeting tells why its check refused the last presentation that no check admitted.
    let elsewhere = met(elsewhere, || None, || false);
    lines.extend([
        format!("a meeting by a passed deadline: {waited}"),
        format!("  of another, once its check refused a presentation: {elsewhere}"),
        format!(
            "  its attestation: {}",
            present(address, &attesting("late"))
        ),
        format!(
            "an attestation whose registration dropped: {}",
            present(address, &attesting("dropped"))
        ),
    ]);
    lines
}

fn awaited(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let (said, heard) = mpsc::channel();
    let meeting = admitted(listener, address, "awaited");
    let sandbox = sandbox(address, attesting("awaited"), PAUSE, (said, "awaited"));
    let met = met_by(meeting, hung());
    let lines = vec![
        format!("{}; the meeting: {met}", heard.recv().unwrap()),
        format!(
            "  its attestation, again: {}",
            present(address, &attesting("awaited"))
        ),
    ];
    sandbox.join().unwrap();
    lines
}

fn early(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let (said, heard) = mpsc::channel();
    let pairs = ["a", "b"].map(|name| {
        let meeting = admitted(listener, address, name);
        (name, meeting, twice(address, &said, name))
    });
    let mut refused: Vec<String> = (0..2).map(|_| heard.recv().unwrap()).collect();
    refused.sort();
    let mut lines = vec![format!("presented early: {}", refused.join("; "))];
    for (name, meeting, sandboxes) in pairs.into_iter().rev() {
        lines.push(format!("  {name}'s meeting: {}", met_by(meeting, hung())));
        for sandbox in sandboxes {
            sandbox.join().unwrap();
        }
    }
    lines
}

fn unchecked(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let (said, heard) = mpsc::channel();
    let [checked, withdrawn] = [(); 2].map(|()| issue(listener, address, hung()));
    let sandboxes = ["checked", "withdrawn"].map(|name| {
        sandbox(
            address,
            attesting(name),
            Duration::ZERO,
            (said.clone(), name),
        )
    });
    // The presentations wait for the checks, which come once they have been read, as a create's
    // do, or never: no outcome rests on which comes first.
    thread::sleep(PAUSE);
    let meeting = admitting(checked, "checked", Ipv4Addr::LOCALHOST);
    drop(withdrawn);
    let met = met_by(meeting, hung());
    let mut told: Vec<String> = (0..2).map(|_| heard.recv().unwrap()).collect();
    told.sort();
    for sandbox in sandboxes {
        sandbox.join().unwrap();
    }
    vec![
        format!("presented before the checks: {}", told.join("; ")),
        format!("  checked's meeting: {met}"),
    ]
}

fn dropped(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let (said, heard) = mpsc::channel();
    let meeting = admitted(listener, address, "c");
    let sandboxes = twice(address, &said, "c");
    let refused = heard.recv().unwrap();
    drop(meeting);
    let closed = heard.recv().unwrap();
    for sandbox in sandboxes {
        sandbox.join().unwrap();
    }
    vec![
        format!("a meeting dropped once presented: {refused}; then {closed}"),
        format!("  its attestation: {}", present(address, &attesting("c"))),
    ]
}

fn stopped(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let meeting = admitted(listener, address, "stopped");
    let looks = Cell::new(0);
    let stopped = || {
        looks.set(looks.get() + 1);
        looks.get() > 2
    };
    let deadline = hung();
    let met = met(meeting, || deadline.remaining(), stopped);
    let returned = deadline.remaining().map_or("past", |_| "before");
    vec![
        format!("a meeting stopped as it waits returned {returned} its deadline: {met}"),
        format!(
            "  its attestation: {}",
            present(address, &attesting("stopped"))
        ),
    ]
}

fn meanwhile(address: SocketAddr, waiting: JoinHandle<String>) -> String {
    let (said, heard) = mpsc::channel();
    let sandbox = sandbox(
        address,
        attesting("meanwhile"),
        Duration::ZERO,
        (said, "meanwhile"),
    );
    let met = waiting.join().unwrap();
    sandbox.join().unwrap();
    format!(
        "the meeting waiting meanwhile: {}; {met}",
        heard.recv().unwrap()
    )
}

/// The sandbox's half, dialing with its attestation, which one meeting admits and none other does.
fn dialed(listener: &Listener, address: SocketAddr) -> Vec<String> {
    let meeting = admitted(listener, address, "dialed");
    let attestation = |bytes: &str| Attestation::try_from(bytes.as_bytes().to_vec()).unwrap();
    // The dial returns once the meeting admits it.
    let sandbox = thread::spawn(move || {
        let dialed = carrier::attested::dial(address, &attestation("dialed")).unwrap();
        writeln!(&dialed, "I am dialed").unwrap();
        // Until the gateway ends the connection.
        let _ = (&dialed).read(&mut [0]);
    });
    let met = met_by(meeting, hung());
    sandbox.join().unwrap();
    let refused = carrier::attested::dial(address, &attestation("unknown")).map(drop);
    let refused = refused.map_err(|error| error.replace(&address.to_string(), "<gateway>"));
    vec![
        format!("the sandbox's half: {met}"),
        format!("  with an attestation that no check admits: {refused:?}"),
    ]
}

fn crowd() -> String {
    let (_listener, address) = listen(HELLO_TIMEOUT);
    let silent: Vec<TcpStream> = (0..PRESENTING_AT_ONCE).map(|_| dial(address)).collect();
    let heard = answered(&mut dial(address));
    drop(silent);
    format!("one past the presentations read at once: heard {heard}")
}

fn turns() -> String {
    let (_listener, address) = listen(HELLO_TIMEOUT);
    let empty = (json!({ "version": PROTOCOL_VERSION }), Vec::new());
    let count = PRESENTING_AT_ONCE + 1;
    let mut heard: Vec<String> = (0..count).map(|_| present(address, &empty)).collect();
    heard.dedup();
    format!("{count} presentations, each in turn: {}", heard.join("; "))
}

#[test]
fn gateway_addresses() {
    check(
        |_| {
            let addresses = [
                "127.0.0.1:0",
                "10.0.0.7:7433",
                "[::1]:7433",
                "0.0.0.0:7433",
                "[::]:7433",
                "[::ffff:0.0.0.0]:7433",
            ];
            (addresses.iter())
                .map(|address| {
                    let parsed = GatewayAddress::try_from(address.parse::<SocketAddr>().unwrap());
                    let parsed = parsed.map_or_else(|error| error, |_| "taken".to_owned());
                    format!("{address}: {parsed}")
                })
                .collect()
        },
        &expect![[r#"
            127.0.0.1:0: taken
            10.0.0.7:7433: taken
            [::1]:7433: taken
            0.0.0.0:7433: the gateway's address 0.0.0.0:7433 is unspecified, which no sandbox can dial: name the address its sandboxes dial
            [::]:7433: the gateway's address [::]:7433 is unspecified, which no sandbox can dial: name the address its sandboxes dial
            [::ffff:0.0.0.0]:7433: the gateway's address [::ffff:0.0.0.0]:7433 is unspecified, which no sandbox can dial: name the address its sandboxes dial"#]],
    );
}

#[test]
fn attested() {
    check(
        |_| {
            let (listener, address) = listen(HELLO_TIMEOUT);
            let (_bounded, bounded_address) = listen(PRESENTS_WITHIN);
            let mut silent = dial(bounded_address);
            let waiting = admitted(&listener, address, "meanwhile");
            let waiting = thread::spawn(|| met_by(waiting, hung()));
            let mut lines = refusals(&listener, address);
            for meeting in [awaited, early, unchecked, dropped, stopped, dialed] {
                lines.extend(meeting(&listener, address));
            }
            lines.push(meanwhile(address, waiting));
            let untold = answered(&mut silent);
            lines.push(format!("the peer silent from the first: heard {untold}"));
            drop(listener);
            let refused = TcpStream::connect(address).map(drop).map_err(|e| e.kind());
            lines.push(format!("a dial once the listener dropped: {refused:?}"));
            lines.extend([crowd(), turns()]);
            lines
        },
        &expect![[r#"
            no attestation: {"message":"the attestation is 0 bytes: expected 1 to 4096","type":"refused"}
            a later version: {"message":"the peer speaks sandbox protocol <later version>: expected <version>, as a peer built from the same Pumpkin does","type":"refused"}
            a field this version lacks: {"message":"the presentation isn't of sandbox protocol <version>'s form: unknown field `later`, expected `version`","type":"refused"}
            an attestation that no check admits: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            an attestation from where its check admits none: {"message":"the attestation opens no session: it attests another sandbox; it comes from 127.0.0.1, where its sandbox isn't: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            a meeting by a passed deadline: TimedOut: no attestation that the sandbox's check admits came by the deadline: expected the sandbox to present it while the deadline lasts
              of another, once its check refused a presentation: TimedOut: no attestation that the sandbox's check admits came by the deadline, and it refused the last attestation that none admitted: it comes from 127.0.0.1, where its sandbox isn't: expected the sandbox to present it while the deadline lasts
              its attestation: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            an attestation whose registration dropped: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            awaited: {"type":"admitted"}; the meeting: met I am awaited
              its attestation, again: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            presented early: a: {"message":"the attestation was presented already, on another connection: expected it once, as it opens one session","type":"refused"}; b: {"message":"the attestation was presented already, on another connection: expected it once, as it opens one session","type":"refused"}
              b's meeting: met I am b
              a's meeting: met I am a
            presented before the checks: checked: {"type":"admitted"}; withdrawn: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
              checked's meeting: met I am checked
            a meeting dropped once presented: c: {"message":"the attestation was presented already, on another connection: expected it once, as it opens one session","type":"refused"}; then c: none
              its attestation: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            a meeting stopped as it waits returned before its deadline: Other: the meeting was stopped before the sandbox's attestation was admitted: expected the sandbox to present it before the stop
              its attestation: {"message":"the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once","type":"refused"}
            the sandbox's half: met I am dialed
              with an attestation that no check admits: Err("presenting the attestation to the gateway at <gateway> failed: it refused the attestation: the attestation opens no session: it attests another sandbox: expected the attestation of a sandbox whose start waits, presented once")
            the meeting waiting meanwhile: meanwhile: {"type":"admitted"}; met I am meanwhile
            the peer silent from the first: heard none
            a dial once the listener dropped: Err(ConnectionRefused)
            one past the presentations read at once: heard none
            101 presentations, each in turn: {"message":"the attestation is 0 bytes: expected 1 to 4096","type":"refused"}"#]],
    );
}

fn endpoint(port: u16) -> Endpoint {
    Endpoint::new(edge::NAME.to_owned(), port).unwrap()
}

/// How a fake that listens answers the grant presented to it.
enum Answers {
    /// It admits it, and says who it is.
    Admits,
    /// It refuses it, as no `sandboxd` does.
    Refuses,
    /// It closes the connection, telling nothing, as a `sandboxd` does a grant not its own.
    Closes,
    /// It answers nothing until the gateway ends the connection, having marked that it read it.
    Stalls(Arc<AtomicBool>),
}

/// A fake that listens behind the stand-in edge, and answers the first connection that reaches it,
/// or the second where the first `closes_first`, as `answers` says. Returns the edge's port, and
/// what it was presented.
fn listening(closes_first: bool, answers: Answers) -> (u16, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = edge::front(listener.local_addr().unwrap());
    let sandbox = thread::spawn(move || {
        if closes_first {
            drop(listener.accept().unwrap());
        }
        let (mut stream, _) = listener.accept().unwrap();
        let presented = read_presentation(&mut stream, REGISTRATION_GRANT_BYTES);
        let presented = presented.unwrap().unwrap();
        match answers {
            Answers::Admits => {
                frame::write(&mut stream, &Admission::Admitted, &[]).unwrap();
                writeln!(stream, "I am the sandbox").unwrap();
                let _ = stream.read(&mut [0]);
            }
            Answers::Refuses => {
                let refused = Admission::Refused {
                    message: "no gateway's".to_owned(),
                };
                frame::write(&mut stream, &refused, &[]).unwrap();
            }
            Answers::Closes => {}
            Answers::Stalls(read) => {
                read.store(true, Ordering::Relaxed);
                let _ = stream.read(&mut [0]);
            }
        }
        presented
    });
    (port, sandbox)
}

fn issued(dialer: &Dialer) -> (RegistrationGrant, Unreached) {
    let (Listening { grant }, unreached) = dialer.issue().unwrap();
    (grant, unreached)
}

fn untrusted() -> String {
    let (_, unreached) = issued(&Dialer::new(edge::web_pki()));
    let edge = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = edge.local_addr().unwrap().port();
    let shown = thread::spawn(move || {
        let (stream, _) = edge.accept().unwrap();
        let shown = edge::server().accept(stream, hung());
        shown.map(drop).map_err(|error| error.kind())
    });
    let met = met_by(unreached.at(endpoint(port)), hung()).replace(&port.to_string(), "$PORT");
    format!("{met}; {:?}", shown.join().unwrap())
}

#[test]
fn dials() {
    check(
        |_| {
            let dialer = Dialer::new(edge::client());
            let (grant, unreached) = issued(&dialer);
            let (port, sandbox) = listening(true, Answers::Admits);
            let reached = met_by(unreached.at(endpoint(port)), hung());
            let presented = sandbox.join().unwrap() == grant.bytes();
            let mut lines = vec![format!(
                "a sandbox that listens once a dial has failed: {reached}; it was presented its \
                 grant: {presented}"
            )];
            for (case, answers) in [
                ("refuses the grant", Answers::Refuses),
                ("closes the connection", Answers::Closes),
            ] {
                let (_, unreached) = issued(&dialer);
                let (port, sandbox) = listening(false, answers);
                let answered = met_once(unreached.at(endpoint(port)));
                sandbox.join().unwrap();
                let answered = answered.replace(&port.to_string(), "$PORT");
                lines.push(format!("a sandbox that {case}: {answered}"));
            }
            let closed = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let (_, unreached) = issued(&dialer);
            let unlistened = met_once(unreached.at(endpoint(closed)));
            lines.push(format!(
                "nothing listening: {}",
                unlistened.replace(&closed.to_string(), "$PORT")
            ));
            lines.push(format!(
                "a certificate the dialer doesn't trust: {}",
                untrusted()
            ));
            let (_, unreached) = issued(&dialer);
            let stopped = met(unreached.at(endpoint(closed)), || Some(HUNG), || true);
            lines.push(format!(
                "stopped: {}",
                stopped.replace(&closed.to_string(), "$PORT")
            ));
            // Stopped once the sandbox has read the grant, as the meeting waits for the admission.
            let (_, unreached) = issued(&dialer);
            let read = Arc::new(AtomicBool::new(false));
            let (port, sandbox) = listening(false, Answers::Stalls(Arc::clone(&read)));
            let stopped = met(
                unreached.at(endpoint(port)),
                || Some(HUNG),
                || read.load(Ordering::Relaxed),
            );
            sandbox.join().unwrap();
            lines.push(format!(
                "stopped as it awaits the admission: {}",
                stopped.replace(&port.to_string(), "$PORT")
            ));
            lines
        },
        &expect![[r#"
            a sandbox that listens once a dial has failed: met I am the sandbox; it was presented its grant: true
            a sandbox that refuses the grant: InvalidData: the sandbox at localhost:$PORT refused the sandbox's grant: no gateway's: expected a sandboxd, which admits it
            a sandbox that closes the connection: TimedOut: the gateway didn't reach the sandbox at localhost:$PORT by the deadline: its last dial failed: the sandbox at localhost:$PORT closed the connection before it admitted the grant: expected its sandboxd to listen there while the deadline lasts
            nothing listening: TimedOut: the gateway didn't reach the sandbox at localhost:$PORT by the deadline: its last dial failed: dialing localhost:$PORT failed: Connection refused (os error 111): expected its sandboxd to listen there while the deadline lasts
            a certificate the dialer doesn't trust: InvalidData: the gateway can't trust the sandbox's endpoint localhost:$PORT: the TLS handshake failed: invalid peer certificate: UnknownIssuer: expected TLS 1.3 from `localhost`, with a certificate trusted for it; Err(InvalidData)
            stopped: Other: the meeting was stopped before the gateway reached the sandbox at localhost:$PORT: expected its sandboxd to listen there before the stop
            stopped as it awaits the admission: Other: the meeting was stopped before the gateway reached the sandbox at localhost:$PORT: expected its sandboxd to listen there before the stop"#]],
    );
}

#[test]
fn listens() {
    check(
        |_| {
            // The sandbox's half, behind the edge, turns a peer that presents another grant away,
            // and then admits the gateway's half.
            let dialer = Dialer::new(edge::client());
            let (Listening { grant }, unreached) = dialer.issue().unwrap();
            let (_, another) = dialer.issue().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = edge::front(listener.local_addr().unwrap());
            let sandbox = thread::spawn(move || {
                let carried = carrier::tunnel::listen(&listener, (&grant, None), hung()).unwrap();
                writeln!(&carried, "I am the sandbox").unwrap();
                said(&carried)
            });
            let refused = met_once(another.at(endpoint(port))).replace(&port.to_string(), "$PORT");
            let wait = Wait {
                left: &|| Some(HUNG),
                stopped: &|| false,
            };
            let carried = unreached.at(endpoint(port)).connect(wait).unwrap();
            writeln!(&carried, "I am the gateway").unwrap();
            vec![
                format!("a peer that presents another grant: {refused}"),
                format!(
                    "the gateway, its grant presented: it heard {}",
                    said(&carried)
                ),
                format!("  the sandbox's half heard {}", sandbox.join().unwrap()),
            ]
        },
        &expect![[r#"
            a peer that presents another grant: TimedOut: the gateway didn't reach the sandbox at localhost:$PORT by the deadline: its last dial failed: the sandbox at localhost:$PORT closed the connection before it admitted the grant: expected its sandboxd to listen there while the deadline lasts
            the gateway, its grant presented: it heard I am the sandbox
              the sandbox's half heard I am the gateway"#]],
    );
}

// What a fake companion does once a connection has its TLS: answer the grant presented as a
// `sandboxd` does, or nothing, having marked that it has come so far.
enum Says {
    Admits,
    Nothing(Arc<AtomicBool>),
}

fn companion_named(name: &str) -> CompanionName {
    CompanionName::try_from(name.to_owned()).unwrap()
}

fn relayed_to(dialer: &Dialer, name: &str) -> (RegistrationGrant, TlsIdentity, Unreached) {
    let (Relayed { grant, identity }, unreached) = dialer.relayed(&companion_named(name)).unwrap();
    (grant, identity, unreached)
}

/// A fake companion named `name`, which serves `server`'s TLS to each connection and does as `says`
/// says. It sends what it was presented.
fn companion(
    server: tls::Server,
    name: &'static str,
    says: Says,
) -> (SocketAddr, Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (heard, presentations) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = server.accept(stream.unwrap(), hung()) else {
                continue;
            };
            if let Says::Nothing(reached) = &says {
                reached.store(true, Ordering::Relaxed);
                // Silent until the gateway ends the connection.
                let _ = (&stream).read(&mut [0]);
                continue;
            }
            let presented = read_presentation(&mut &stream, REGISTRATION_GRANT_BYTES);
            let Ok(Some(presented)) = presented else {
                continue;
            };
            // Nothing receives it once the case has its outcome.
            let _ = heard.send(presented);
            frame::write(&mut &stream, &Admission::Admitted, &[]).unwrap();
            writeln!(&stream, "I am {name}").unwrap();
            let _ = (&stream).read(&mut [0]);
        }
    });
    (address, presentations)
}

/// Whether `carried` holds none of the bytes of a meeting whose grant is `grant`. Those are the
/// grant's bytes, and what each frame of the meeting's holds.
fn unread(carried: &[&[u8]], grant: &RegistrationGrant) -> bool {
    let meeting: [&[u8]; 4] = [grant.bytes(), b"\"type\"", b"\"version\"", b"I am"];
    let holds = |needle: &[u8]| {
        (carried.iter()).any(|carried| carried.windows(needle.len()).any(|at| at == needle))
    };
    !meeting.into_iter().any(holds)
}

#[test]
fn relayed_meetings() {
    check(
        |_| {
            let dialer = Dialer::new(edge::client());
            let met = ["scheduler", "swe-000"].map(|name| {
                let (grant, identity, unreached) = relayed_to(&dialer, name);
                let (address, heard) = companion(relayed::server(&identity), name, Says::Admits);
                (name, grant, unreached, address, heard)
            });
            let behind =
                (met.iter()).map(|(name, .., address, _)| (companion_named(name), *address));
            let relay = relayed::relay(behind.collect());
            let port = edge::front(relay.address);
            let lines = met.map(|(name, grant, unreached, _, heard)| {
                let met = met_by(unreached.at(endpoint(port)), hung());
                let presented = heard.recv_timeout(HUNG).unwrap() == grant.bytes();
                let relayed::Carried {
                    to_companion,
                    to_gateway,
                } = relay.ended();
                // Each way begins with a record of TLS's handshake, so the relay did carry it.
                let tls = [&to_companion, &to_gateway].map(|sent| sent.starts_with(&[0x16, 0x03]));
                let unread = unread(&[&to_companion, &to_gateway], &grant);
                format!(
                    "companion `{name}`, through its sandbox's relay: {met}; it was presented its \
                     grant: {presented}\n  the relay carried TLS each way: {tls:?}, and none of \
                     the meeting's bytes: {unread}"
                )
            });
            lines.to_vec()
        },
        &expect![[r#"
            companion `scheduler`, through its sandbox's relay: met I am scheduler; it was presented its grant: true
              the relay carried TLS each way: [true, true], and none of the meeting's bytes: true
            companion `swe-000`, through its sandbox's relay: met I am swe-000; it was presented its grant: true
              the relay carried TLS each way: [true, true], and none of the meeting's bytes: true"#]],
    );
}

/// A relay behind an edge, which carries to one fake companion, named `name`. That one serves
/// `server`'s TLS and does as `says` says. Returns the edge's port and the relay.
fn relayed_behind(name: &'static str, server: tls::Server, says: Says) -> (u16, relayed::Relay) {
    let (address, _) = companion(server, name, says);
    let relay = relayed::relay(BTreeMap::from([(companion_named(name), address)]));
    (edge::front(relay.address), relay)
}

/// Waits for a connection that `relay` carried to end, and says whether it is [`unread`].
fn ended_unread(relay: &relayed::Relay, grant: &RegistrationGrant) -> bool {
    let relayed::Carried {
        to_companion,
        to_gateway,
    } = relay.ended();
    unread(&[&to_companion, &to_gateway], grant)
}

/// What became of the meeting of `unreached` at the relay behind the edge's `port`, as `meet` meets
/// it.
fn relay_met(
    unreached: Unreached,
    port: u16,
    meet: impl FnOnce(Box<dyn Pending>) -> String,
) -> String {
    meet(unreached.at(endpoint(port))).replace(&port.to_string(), "$PORT")
}

#[test]
fn untrusted_companions() {
    check(
        |_| {
            let dialer = Dialer::new(edge::client());
            // Each meeting dials once, as a companion that it can't trust fails it for good.
            let refused = |name: &'static str, server: tls::Server| {
                let (grant, _, unreached) = relayed_to(&dialer, name);
                let (port, relay) = relayed_behind(name, server, Says::Admits);
                let met = relay_met(unreached, port, |meeting| met_by(meeting, hung()));
                assert!(ended_unread(&relay, &grant));
                met
            };
            let (_, another, _) = relayed_to(&dialer, "swe-000");
            let foreign = refused("scheduler", relayed::server(&another));
            let (_, again, _) = relayed_to(&dialer, "scheduler");
            let rekeyed = refused("scheduler", relayed::server(&again));
            let public = refused(edge::OTHER_NAME, edge::other_server());
            // The relay presents for the companion, in the clear, and hears what the gateway sends.
            let (grant, _, unreached) = relayed_to(&dialer, "scheduler");
            let (heard, answers) = mpsc::channel();
            let port = edge::front_of(move |mut stream| {
                read_route(&mut stream).unwrap();
                frame::write(&mut stream, &Admission::Admitted, &[]).unwrap();
                let mut answered = Vec::new();
                let _ = stream.read_to_end(&mut answered);
                heard.send(answered).unwrap();
            });
            let answering = relay_met(unreached, port, |meeting| met_by(meeting, hung()));
            assert!(unread(&[&answers.recv_timeout(HUNG).unwrap()], &grant));
            vec![
                format!("the certificate issued for another companion: {foreign}"),
                format!("one issued for its name later, of another key: {rekeyed}"),
                format!("one for its name that the dialer's own roots vouch for: {public}"),
                format!("a relay that answers for the companion: {answering}"),
            ]
        },
        &expect![[r#"
            the certificate issued for another companion: InvalidData: the gateway can't trust companion `scheduler` behind the relay at localhost:$PORT: the TLS handshake failed: invalid peer certificate: UnknownIssuer: expected TLS 1.3 from `scheduler`, with a certificate trusted for it
            one issued for its name later, of another key: InvalidData: the gateway can't trust companion `scheduler` behind the relay at localhost:$PORT: the TLS handshake failed: invalid peer certificate: BadSignature: expected TLS 1.3 from `scheduler`, with a certificate trusted for it
            one for its name that the dialer's own roots vouch for: InvalidData: the gateway can't trust companion `companion` behind the relay at localhost:$PORT: the TLS handshake failed: invalid peer certificate: UnknownIssuer: expected TLS 1.3 from `companion`, with a certificate trusted for it
            a relay that answers for the companion: InvalidData: the gateway can't trust companion `scheduler` behind the relay at localhost:$PORT: the TLS handshake failed: received corrupt message of type InvalidContentType: expected TLS 1.3 from `scheduler`, with a certificate trusted for it"#]],
    );
}

#[test]
fn closing_relays() {
    check(
        |_| {
            let dialer = Dialer::new(edge::client());
            let once = |port: u16| {
                let (_, _, unreached) = relayed_to(&dialer, "scheduler");
                relay_met(unreached, port, met_once)
            };
            let unrouted = once(edge::front_of(drop));
            let refused = once(edge::front_of(|mut stream| {
                read_route(&mut stream).unwrap();
            }));
            // The relay takes the handshake's start, and answers with the header of a TLS record
            // alone, as a server's answer cut short.
            let cut = once(edge::front_of(|mut stream| {
                read_route(&mut stream).unwrap();
                stream.read_exact(&mut [0; 5]).unwrap();
                stream.write_all(&[0x16, 0x03, 0x03, 0x00, 0x40]).unwrap();
            }));
            vec![
                format!("a relay that closes before the route: {unrouted}"),
                format!("one that closes at the route: {refused}"),
                format!("one that closes in the companion's handshake: {cut}"),
            ]
        },
        &expect![[r#"
            a relay that closes before the route: TimedOut: the gateway didn't reach companion `scheduler` through its sandbox's relay at localhost:$PORT by the deadline: its last dial failed: the relay at localhost:$PORT closed the connection before the TLS handshake with companion `scheduler` was done: expected its sandboxd to listen there while the deadline lasts
            one that closes at the route: TimedOut: the gateway didn't reach companion `scheduler` through its sandbox's relay at localhost:$PORT by the deadline: its last dial failed: the relay at localhost:$PORT closed the connection before the TLS handshake with companion `scheduler` was done: expected its sandboxd to listen there while the deadline lasts
            one that closes in the companion's handshake: TimedOut: the gateway didn't reach companion `scheduler` through its sandbox's relay at localhost:$PORT by the deadline: its last dial failed: the relay at localhost:$PORT closed the connection before the TLS handshake with companion `scheduler` was done: expected its sandboxd to listen there while the deadline lasts"#]],
    );
}

#[test]
fn unmet_companions() {
    check(
        |_| {
            let dialer = Dialer::new(edge::client());
            // Each deadline passes once its peer has stalled, and bounds each dial till then.
            let until = |stalled: Arc<AtomicBool>| {
                move |meeting| {
                    let left = || (!stalled.load(Ordering::Relaxed)).then_some(STALL_BOUND);
                    met(meeting, left, || false)
                }
            };
            // The relay holds the connection and carries nothing, until the gateway ends it.
            let (stalled, (end, ends)) = (Arc::new(AtomicBool::new(false)), mpsc::channel());
            let reached = Arc::clone(&stalled);
            let port = edge::front_of(move |mut stream| {
                read_route(&mut stream).unwrap();
                reached.store(true, Ordering::Relaxed);
                let _ = stream.read_to_end(&mut Vec::new());
                let _ = end.send(());
            });
            let (_, _, unreached) = relayed_to(&dialer, "scheduler");
            let uncarried = relay_met(unreached, port, until(stalled));
            ends.recv_timeout(HUNG).unwrap();
            // The companion takes the TLS handshake, then neither reads nor answers.
            let (grant, identity, unreached) = relayed_to(&dialer, "scheduler");
            let stalled = Arc::new(AtomicBool::new(false));
            let says = Says::Nothing(Arc::clone(&stalled));
            let (port, relay) = relayed_behind("scheduler", relayed::server(&identity), says);
            let silent = relay_met(unreached, port, until(stalled));
            assert!(ended_unread(&relay, &grant));
            vec![
                format!("a relay that carries nothing: {uncarried}"),
                format!("a companion that admits nothing: {silent}"),
            ]
        },
        &expect![[r#"
            a relay that carries nothing: TimedOut: the gateway didn't reach companion `scheduler` through its sandbox's relay at localhost:$PORT by the deadline: its last dial failed: companion `scheduler` behind the relay at localhost:$PORT: the TLS handshake wasn't done by its deadline: expected TLS 1.3 from `scheduler`, with a certificate trusted for it: expected its sandboxd to listen there while the deadline lasts
            a companion that admits nothing: TimedOut: the gateway didn't reach companion `scheduler` through its sandbox's relay at localhost:$PORT by the deadline: its last dial failed: companion `scheduler` through its sandbox's relay at localhost:$PORT closed the connection before it admitted the grant: expected its sandboxd to listen there while the deadline lasts"#]],
    );
}
