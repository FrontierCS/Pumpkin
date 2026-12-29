#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;

use carrier::Dialer;
use runtime::{Bodies, DriverUse, Signal, Stopped};
use rustix::process::{Signal as Sent, getpid, kill_process};
use schema::frame;
use schema::ir::{self, Name};
use schema::sandbox::{Entry, FromSandbox, Hello, RelativePath, ToSandbox, file_mode};
use schema::workflow::body::Target;
use serde_json::{Map, Value};
use test_support::TestDir;

use crate::run::with_prepared;
use crate::sim::Sim;

const PRINTED: &[u8] = b"so far";

fn at_work(mut gateway: UnixStream) {
    frame::write(&mut gateway, &Hello { gpus: None }, &[]).unwrap();
    while let Ok(Some((asked, _))) = frame::read::<ToSandbox>(&mut gateway) {
        let mut say = |said, body: &[u8]| frame::write(&mut gateway, &said, body).unwrap();
        match asked {
            ToSandbox::Start { stream, .. } => {
                say(FromSandbox::Done { stream }, &[]);
                kill_process(getpid(), Sent::TERM).unwrap();
            }
            ToSandbox::End { stream } | ToSandbox::Freeze { stream } => {
                say(FromSandbox::Done { stream }, &[]);
            }
            ToSandbox::Collect { stream, .. } => {
                let entry = Entry::File {
                    path: RelativePath::from_static("command.stdout"),
                    size: PRINTED.len() as u64,
                    mode: file_mode(),
                };
                say(FromSandbox::Entry { stream, entry }, &[]);
                say(FromSandbox::Data { stream }, PRINTED);
                say(FromSandbox::End { stream }, &[]);
            }
            _ => {}
        }
    }
}

struct NoBodies;

impl Bodies for NoBodies {
    fn stack_bytes(&self) -> usize {
        0
    }

    fn job(
        &self,
        _body: &ir::Body,
        _keywords: &Map<String, Value>,
        _arguments: &BTreeMap<Name, ir::ArgumentValue>,
        _target: &mut dyn Target,
    ) -> Result<Vec<(Name, Value)>, String> {
        Err("the run was to stop before any call".to_owned())
    }

    fn final_call(
        &self,
        _body: &ir::FinalBody,
        _keywords: &Map<String, Value>,
        _outputs: &[(Name, Option<usize>)],
        _target: &mut dyn Target,
    ) -> Result<Vec<(Name, Value)>, String> {
        Err("the run was to stop before any call".to_owned())
    }
}

#[test]
fn keeps_what_its_agent_printed_and_then_ends_its_sandbox() {
    let dir = TestDir::new();
    let sim = Sim::new().playing(at_work);
    stdx::signal::catch(&[Sent::TERM]).unwrap();
    let record = with_prepared(&sim, (dir.path(), &dir.path().join("runs")), |run| {
        let run = run.unwrap();
        let record = run.dir().to_owned();
        let unused = || DriverUse {
            cpu: None,
            children_cpu: None,
            peak_memory_bytes: None,
            job: None,
        };
        let dialer = Dialer::new(test_support::edge::client());
        let sandboxd = Path::new("sandboxd");
        let ended = run.execute(sandboxd, &dialer, &NoBodies, || Ok(()), unused);
        assert_eq!(ended.unwrap_err(), Stopped::Interrupted(Signal::Term));
        record
    });
    let printed = fs::read(record.join("agents/agent/log/command.stdout"));
    assert_eq!(printed.unwrap(), PRINTED);
}
