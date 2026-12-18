use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::time::Duration;

use simple_dns::rdata::{CNAME, RData};
use simple_dns::{CLASS, Name, Packet, PacketFlag, RCODE, ResourceRecord, TYPE};
use stdx::net::dns::{Lookup, Query, Resolver};
use stdx::net::wait_readable;
use stdx::reactor::Interest;

const NOW: Duration = Duration::from_secs(13);
const BY: Duration = Duration::from_secs(60);
const HOST: &str = "models.example";
const LOOPBACK: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);
const V4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 12);
const V6: Ipv6Addr = Ipv6Addr::LOCALHOST;

#[test]
fn literals_and_hosts_need_no_nameserver() {
    let resolver = Resolver::new(
        "::1 alias Models.Example # ignore\n192.0.2.12 alias localhost\n",
        &[],
    );
    for (name, addresses) in [
        (
            "LocalHost.",
            vec![(Ipv4Addr::LOCALHOST, 443).into(), (V6, 443).into()],
        ),
        ("[::1]", vec![SocketAddr::from((V6, 443))]),
        ("192.0.2.12", vec![SocketAddr::from((V4, 443))]),
        ("alias", vec![(V6, 443).into(), (V4, 443).into()]),
        ("models.example.", vec![(V6, 443).into()]),
    ] {
        let Lookup::Ready(result) = resolver.start(name, 443, NOW, BY).unwrap() else {
            panic!("a local entry attempted a DNS lookup")
        };
        assert_eq!(result, addresses);
    }
    assert!(resolver.start("ignore", 443, NOW, BY).is_err());
    assert!(resolver.start("models..example", 443, NOW, BY).is_err());
    assert!(
        matches!(resolver.start(HOST, 443, NOW, NOW), Err(e) if e.kind() == ErrorKind::TimedOut)
    );
}

#[expect(clippy::panic, reason = "a test helper fails the test that calls it")]
fn start(servers: &[SocketAddr], by: Duration) -> Query {
    let resolver = Resolver::new("", servers);
    let Lookup::Pending(query) = resolver.start(HOST, 443, NOW, by).unwrap() else {
        panic!("expected a network query")
    };
    query
}

fn reply(server: &UdpSocket, query: &mut Query, kind: TYPE, now: Duration) -> Packet<'static> {
    assert_eq!(
        query.interest(),
        Interest::Write,
        "a query sends its question first"
    );
    assert_eq!(
        query.advance(now).unwrap(),
        None,
        "a query has no answer before the server replies"
    );
    let mut buffer = [0; 512];
    let (n, client) = server.recv_from(&mut buffer).unwrap();
    let mut packet = Packet::parse(&buffer[..n]).unwrap();
    assert!(
        packet.has_flags(PacketFlag::RECURSION_DESIRED),
        "a stub resolver asks the server to recurse"
    );
    let question = packet.questions.pop().unwrap();
    assert_eq!(
        question.qtype,
        kind.into(),
        "the query asks for the type of record it was given"
    );
    assert_eq!(
        question.qname,
        Name::new(HOST).unwrap(),
        "the query asks about the host it was given"
    );
    server.connect(client).unwrap();
    let mut answer = Packet::new_reply(packet.id());
    answer.questions.push(question.into_owned());
    answer
}

fn record(name: &'static str, data: RData<'static>) -> ResourceRecord<'static> {
    ResourceRecord::new(Name::new(name).unwrap(), CLASS::IN, 30, data)
}

#[test]
fn only_the_queried_name_and_its_aliases_supply_addresses() {
    let server = UdpSocket::bind(LOOPBACK).unwrap();
    let mut query = start(&[server.local_addr().unwrap()], BY);
    let mut a = reply(&server, &mut query, TYPE::A, NOW);
    let mut aaaa = reply(&server, &mut query, TYPE::AAAA, NOW);
    assert_eq!(query.interest(), Interest::Read);
    let deadline = query.deadline();
    let mut wrong_id = a.clone();
    wrong_id.set_id(!a.id());
    let mut wrong_name = a.clone();
    wrong_name.questions[0].qname = Name::new("other.example").unwrap();
    let mut cycle = a.clone();
    cycle
        .answers
        .push(record(HOST, RData::CNAME(CNAME(Name::new(HOST).unwrap()))));
    let mut mismatch = a.clone();
    mismatch.questions[0].qtype = TYPE::AAAA.into();
    a.answers.push(record(
        "other.example",
        RData::A(Ipv4Addr::LOCALHOST.into()),
    ));
    for bytes in [
        vec![0; 4],
        vec![0; 600],
        wrong_id.build_bytes_vec().unwrap(),
        wrong_name.build_bytes_vec().unwrap(),
        mismatch.build_bytes_vec().unwrap(),
        cycle.build_bytes_vec_compressed().unwrap(),
        a.build_bytes_vec().unwrap(),
    ] {
        server.send(&bytes).unwrap();
        assert_eq!(query.advance(NOW).unwrap(), None);
        assert_eq!(query.deadline(), deadline);
    }
    a.answers.push(record("edge.example", RData::A(V4.into())));
    a.answers.push(record(
        HOST,
        RData::CNAME(CNAME(Name::new("edge.example").unwrap())),
    ));
    aaaa.answers.push(record(HOST, RData::AAAA(V6.into())));
    let v6 = aaaa.build_bytes_vec_compressed().unwrap();
    for _ in 0..2 {
        server.send(&v6).unwrap();
        assert_eq!(query.advance(NOW).unwrap(), None);
    }
    server
        .send(&a.build_bytes_vec_compressed().unwrap())
        .unwrap();
    assert_eq!(
        query.advance(NOW).unwrap().unwrap(),
        [(V4, 443).into(), (V6, 443).into()]
    );
}

#[test]
fn a_retry_changes_servers_without_extending_the_callers_deadline() {
    let slow = UdpSocket::bind(LOOPBACK).unwrap();
    let next = UdpSocket::bind(LOOPBACK).unwrap();
    let servers = [slow.local_addr().unwrap(), next.local_addr().unwrap()];
    let by = NOW + Duration::from_secs(7);
    let mut query = start(&servers, by);
    let retry = query.deadline();
    assert_eq!(retry, NOW + Duration::from_secs(5));
    assert_eq!(query.advance(retry).unwrap(), None);
    assert_eq!(query.deadline(), by);
    let mut answer = reply(&next, &mut query, TYPE::A, retry);
    reply(&next, &mut query, TYPE::AAAA, retry);
    answer.answers.push(record(HOST, RData::A(V4.into())));
    next.send(&answer.build_bytes_vec().unwrap()).unwrap();
    assert_eq!(query.advance(by).unwrap_err().kind(), ErrorKind::TimedOut);

    let mut query = start(&servers[..1], BY);
    assert_eq!(query.advance(query.deadline()).unwrap(), None);
    assert_eq!(
        query.advance(query.deadline()).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
}

#[test]
fn a_failed_family_does_not_discard_the_other_answer() {
    for failed_first in [true, false] {
        let server = UdpSocket::bind(LOOPBACK).unwrap();
        let mut query = start(&[server.local_addr().unwrap()], BY);
        let mut a = reply(&server, &mut query, TYPE::A, NOW);
        let mut aaaa = reply(&server, &mut query, TYPE::AAAA, NOW);
        a.answers.push(record(HOST, RData::A(V4.into())));
        *aaaa.rcode_mut() = RCODE::ServerFailure;
        for packet in if failed_first { [aaaa, a] } else { [a, aaaa] } {
            server.send(&packet.build_bytes_vec().unwrap()).unwrap();
        }
        assert_eq!(query.advance(NOW).unwrap(), None);
        assert_eq!(query.advance(NOW).unwrap(), Some(vec![(V4, 443).into()]));
    }
}

#[test]
fn a_failed_family_and_an_empty_answer_retry_on_the_next_server() {
    let first = UdpSocket::bind(LOOPBACK).unwrap();
    let next = UdpSocket::bind(LOOPBACK).unwrap();
    let mut query = start(
        &[first.local_addr().unwrap(), next.local_addr().unwrap()],
        BY,
    );
    let mut a = reply(&first, &mut query, TYPE::A, NOW);
    let aaaa = reply(&first, &mut query, TYPE::AAAA, NOW);
    *a.rcode_mut() = RCODE::Refused;
    for packet in [a, aaaa] {
        assert_eq!(query.interest(), Interest::Read);
        first.send(&packet.build_bytes_vec().unwrap()).unwrap();
        assert_eq!(query.advance(NOW).unwrap(), None);
    }
    reply(&next, &mut query, TYPE::A, NOW);
}

#[test]
fn one_silent_family_does_not_block_a_usable_address() {
    let server = UdpSocket::bind(LOOPBACK).unwrap();
    let mut query = start(&[server.local_addr().unwrap()], BY);
    reply(&server, &mut query, TYPE::A, NOW);
    let mut answer = reply(&server, &mut query, TYPE::AAAA, NOW);
    answer.answers.push(record(HOST, RData::AAAA(V6.into())));
    server.send(&answer.build_bytes_vec().unwrap()).unwrap();
    assert_eq!(query.advance(NOW).unwrap(), None);
    assert_eq!(query.deadline(), NOW + Duration::from_millis(50));
    assert_eq!(
        query.advance(query.deadline()).unwrap(),
        Some(vec![(V6, 443).into()])
    );
}

#[test]
fn truncation_retries_over_tcp_with_the_same_deadline() {
    let listener = TcpListener::bind(LOOPBACK).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = UdpSocket::bind(addr).unwrap();
    let mut query = start(&[addr], BY);
    let deadline = query.deadline();
    let mut a = reply(&server, &mut query, TYPE::A, NOW);
    let aaaa = reply(&server, &mut query, TYPE::AAAA, NOW);
    a.set_flags(PacketFlag::TRUNCATION);
    server.send(&a.build_bytes_vec().unwrap()).unwrap();
    assert_eq!(query.advance(NOW).unwrap(), None);
    assert_eq!(query.deadline(), deadline);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_nodelay(true).unwrap();
    a.remove_flags(PacketFlag::TRUNCATION);
    a.answers.push(record(HOST, RData::A(V4.into())));
    for packet in [a, aaaa] {
        assert_eq!(query.interest(), Interest::Write);
        assert_eq!(query.advance(NOW).unwrap(), None);
        let mut len = [0; 2];
        peer.read_exact(&mut len).unwrap();
        let mut bytes = vec![0; usize::from(u16::from_be_bytes(len))];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(Packet::parse(&bytes).unwrap().id(), packet.id());
        let response = packet.build_bytes_vec().unwrap();
        peer.write_all(&u16::try_from(response.len()).unwrap().to_be_bytes())
            .unwrap();
        peer.write_all(&response).unwrap();
    }
    loop {
        assert_eq!(query.interest(), Interest::Read);
        wait_readable(&query, Duration::MAX).unwrap();
        if let Some(addrs) = query.advance(NOW).unwrap() {
            assert_eq!(addrs, [SocketAddr::from((V4, 443))]);
            break;
        }
    }
}

#[test]
fn negative_replies_end_the_lookup() {
    let server = UdpSocket::bind(LOOPBACK).unwrap();
    let mut query = start(&[server.local_addr().unwrap()], BY);
    let mut a = reply(&server, &mut query, TYPE::A, NOW);
    reply(&server, &mut query, TYPE::AAAA, NOW);
    *a.rcode_mut() = RCODE::NameError;
    server.send(&a.build_bytes_vec().unwrap()).unwrap();
    assert_eq!(query.advance(NOW).unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn a_long_address_list_cannot_hide_the_other_family() {
    use std::fmt::Write as _;
    let mut hosts = String::new();
    for n in 1..=17 {
        writeln!(hosts, "192.0.2.{n} mixed").unwrap();
    }
    hosts.push_str("2001:db8::1 mixed\n2001:db8::2 mixed\n");
    let resolver = Resolver::new(&hosts, &[]);
    let Lookup::Ready(addresses) = resolver.start("mixed", 443, NOW, BY).unwrap() else {
        panic!("a hosts entry must be immediately available")
    };
    assert_eq!(addresses.len(), 19);
    let expected: [SocketAddr; 4] = [
        "192.0.2.1:443",
        "[2001:db8::1]:443",
        "192.0.2.2:443",
        "[2001:db8::2]:443",
    ]
    .map(|s| s.parse().unwrap());
    assert_eq!(addresses[..4], expected);
}
