#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::thread;

use aws::imds::Imds;

fn serve(replies: &[(&'static str, &'static str)]) -> (Imds, thread::JoinHandle<Vec<String>>) {
    let replies = replies.to_vec();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        replies
            .into_iter()
            .map(|(status, body)| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut head = String::new();
                while reader.read_line(&mut head).unwrap() > 0 && !head.ends_with("\r\n\r\n") {}
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
                head.to_ascii_lowercase()
            })
            .collect()
    });
    (Imds::at(format!("http://{address}/latest")), handle)
}

#[test]
fn imds_contract() {
    let (imds, server) = serve(&[("200 OK", "tok"), ("200 OK", "10.0.1.42\n")]);
    assert_eq!(imds.local_ipv4().unwrap(), Ipv4Addr::new(10, 0, 1, 42));
    let reqs = server.join().unwrap();
    assert!(reqs[0].starts_with("put /latest/api/token "));
    assert!(reqs[0].contains("x-aws-ec2-metadata-token-ttl-seconds: 60\r\n"));
    assert!(reqs[1].starts_with("get /latest/meta-data/local-ipv4 "));
    assert!(reqs[1].contains("x-aws-ec2-metadata-token: tok\r\n"));

    let (imds, server) = serve(&[("200 OK", "tok"), ("200 OK", "203.0.113.7")]);
    assert_eq!(imds.public_ipv4().unwrap(), Ipv4Addr::new(203, 0, 113, 7));
    let reqs = server.join().unwrap();
    assert!(reqs[1].starts_with("get /latest/meta-data/public-ipv4 "));

    let (imds, server) = serve(&[("403 Forbidden", "")]);
    assert!(imds.local_ipv4().unwrap_err().contains("403"));
    assert_eq!(server.join().unwrap().len(), 1);

    let (imds, server) = serve(&[("200 OK", "tok"), ("404 Not Found", "")]);
    assert!(imds.public_ipv4().unwrap_err().contains("404"));
    assert_eq!(server.join().unwrap().len(), 2);

    let (imds, server) = serve(&[("200 OK", "tok"), ("200 OK", "not-an-ip")]);
    let error = imds.local_ipv4().unwrap_err();
    assert!(error.contains("local-ipv4") && error.contains("not-an-ip"));
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs an EC2 host with IMDSv2"]
fn live_local_ipv4() {
    assert!(!Imds::ec2().local_ipv4().unwrap().is_unspecified());
}
