use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};

use simple_dns::rdata::RData;
use simple_dns::{CLASS, Name, OPCODE, Packet, PacketFlag, Question, RCODE, TYPE};

const TYPES: [TYPE; 2] = [TYPE::A, TYPE::AAAA];
const MAX_ALIASES: usize = 16;

pub(super) struct Questions {
    name: Name<'static>,
    port: u16,
    ids: [u16; 2],
    pub(super) requests: [Vec<u8>; 2],
    replies: [Family; 2],
}

enum Family {
    Waiting,
    Failed,
    Answer(Vec<SocketAddr>),
}

pub(super) enum Reply {
    Ignore,
    Retry,
    Truncated,
    Pending,
    Complete,
}

impl Questions {
    pub(super) fn try_new(host: &str, port: u16, ids: [u16; 2]) -> io::Result<Self> {
        if host.len() > 253 || host.contains('\\') || host.split('.').any(str::is_empty) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let name = Name::new(host).map_err(|_| ErrorKind::InvalidInput)?;
        if !name.is_valid_hostname() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut requests = [vec![0; 2], vec![0; 2]];
        for (i, bytes) in requests.iter_mut().enumerate() {
            let mut packet = Packet::new_query(ids[i]);
            packet.set_flags(PacketFlag::RECURSION_DESIRED);
            packet.questions.push(Question::new(
                name.clone(),
                TYPES[i].into(),
                CLASS::IN.into(),
                false,
            ));
            // TCP uses the two-byte length prefix. UDP skips it.
            packet.write_to(bytes).map_err(io::Error::other)?;
            let len = u16::try_from(bytes.len() - 2).map_err(io::Error::other)?;
            bytes[..2].copy_from_slice(&len.to_be_bytes());
        }
        Ok(Self {
            name: name.into_owned(),
            port,
            ids,
            requests,
            replies: [Family::Waiting, Family::Waiting],
        })
    }

    pub(super) fn receive(&mut self, bytes: &[u8]) -> Reply {
        let Ok(packet) = Packet::parse(bytes) else {
            return Reply::Ignore;
        };
        let [question] = packet.questions.as_slice() else {
            return Reply::Ignore;
        };
        let Some(i) = self.ids.iter().position(|&id| id == packet.id()) else {
            return Reply::Ignore;
        };
        if !matches!(self.replies[i], Family::Waiting)
            || !packet.has_flags(PacketFlag::RESPONSE)
            || packet.opcode() != OPCODE::StandardQuery
            || question.qname != self.name
            || question.qtype != TYPES[i].into()
            || question.qclass != CLASS::IN.into()
            || question.unicast_response
        {
            return Reply::Ignore;
        }
        if packet.has_flags(PacketFlag::TRUNCATION) {
            return Reply::Truncated;
        }
        self.replies[i] = match packet.rcode() {
            RCODE::NoError => {
                let Some(addrs) = addresses(&packet, &question.qname, TYPES[i], self.port) else {
                    return Reply::Ignore;
                };
                Family::Answer(addrs)
            }
            RCODE::NameError => return Reply::Complete,
            RCODE::FormatError
            | RCODE::ServerFailure
            | RCODE::NotImplemented
            | RCODE::Refused
            | RCODE::YXDOMAIN
            | RCODE::YXRRSET
            | RCODE::NXRRSET
            | RCODE::NOTAUTH
            | RCODE::NOTZONE
            | RCODE::BADVERS
            | RCODE::Reserved => Family::Failed,
        };
        match self.replies {
            [Family::Waiting, _] | [_, Family::Waiting] => Reply::Pending,
            [Family::Failed, _] | [_, Family::Failed] => Reply::Retry,
            [Family::Answer(_), Family::Answer(_)] => Reply::Complete,
        }
    }

    pub(super) fn retry(&mut self) {
        self.replies = [Family::Waiting, Family::Waiting];
    }

    pub(super) fn answered(&self) -> bool {
        self.replies
            .iter()
            .any(|reply| matches!(reply, Family::Answer(addrs) if !addrs.is_empty()))
    }

    pub(super) fn finish(&mut self) -> io::Result<Vec<SocketAddr>> {
        let mut addresses = Vec::new();
        for reply in &mut self.replies {
            if let Family::Answer(addrs) = reply {
                addresses.append(addrs);
            }
        }
        if addresses.is_empty() {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(super::interleave(addresses))
    }
}

// Follow only the queried name's aliases in the answer section. Referrals and
// additional records are not addresses of the requested host.
fn addresses<'a>(
    packet: &'a Packet<'a>,
    mut name: &'a Name<'a>,
    kind: TYPE,
    port: u16,
) -> Option<Vec<SocketAddr>> {
    let mut result = Vec::new();
    for _ in 0..=MAX_ALIASES {
        let mut alias = None;
        for rr in &packet.answers {
            if rr.class != CLASS::IN || rr.cache_flush || rr.name != *name {
                continue;
            }
            let ip = match (&rr.rdata, kind) {
                (RData::A(a), TYPE::A) => IpAddr::V4(a.address.into()),
                (RData::AAAA(a), TYPE::AAAA) => IpAddr::V6(a.address.into()),
                (RData::CNAME(cname), _) => {
                    if alias.replace(&cname.0).is_some() {
                        return None;
                    }
                    continue;
                }
                _ => continue,
            };
            result.push(SocketAddr::new(ip, port));
        }
        let Some(target) = alias else {
            return (packet.answers.is_empty() || !result.is_empty()).then_some(result);
        };
        if !result.is_empty() {
            return None;
        }
        name = target;
    }
    None
}
