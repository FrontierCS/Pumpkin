//! The interpreter sees the captured sources and one logical target. It has no WASI imports.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use lang::{Bounds, Host, Label, Loader};
use schema::ir::{AbsolutePath, Argv, Container, Name};
use schema::sandbox::op::RunnerOutput;
use schema::workflow::body::Target;

use crate::wire::{
    Answer, Context, Invocation, MESSAGE_BYTES, Message, Output, Request, decode, encode,
};

#[link(wasm_import_module = "pumpkin")]
unsafe extern "C" {
    fn read(pointer: *mut u8, size: usize);
    fn send(pointer: *const u8, size: usize) -> usize;
}

fn receive(size: usize) -> Result<Vec<u8>, String> {
    if size > MESSAGE_BYTES {
        return Err("worker message exceeds its byte limit".into());
    }
    let mut bytes = vec![0; size];
    // The host checks the length and writes exactly these bytes before returning.
    unsafe { read(bytes.as_mut_ptr(), size) };
    Ok(bytes)
}

fn emit(message: &Message) -> Result<usize, String> {
    let bytes = encode(message)?;
    // The message outlives the suspension. No guest memory is borrowed by the host
    // when it resumes us with the length of its reply.
    Ok(unsafe { send(bytes.as_ptr(), bytes.len()) })
}

struct Sources;

impl Loader for Sources {
    fn load(&mut self, label: &Label) -> Result<String, String> {
        let size = emit(&Message::Source(label.clone()))?;
        String::from_utf8(receive(size)?).map_err(|e| e.to_string())
    }
}

struct Sandbox<'a> {
    caller: Option<&'a str>,
}

fn perform(request: Request) -> Result<Answer, String> {
    let size = emit(&Message::Target(request))?;
    decode::<Result<Answer, String>>(&receive(size)?)?
}

fn done(request: Request) -> Result<(), String> {
    match perform(request)? {
        Answer::Done => Ok(()),
        _ => Err("expected the target to confirm completion".into()),
    }
}

fn text(request: Request) -> Result<String, String> {
    match perform(request)? {
        Answer::Text(text) => Ok(text),
        _ => Err("expected text from the target".into()),
    }
}

impl Target for Sandbox<'_> {
    fn caller(&self) -> Option<&str> {
        self.caller
    }

    fn put(&mut self, path: &AbsolutePath, input_slot: usize) -> Result<(), String> {
        done(Request::Put {
            path: path.clone(),
            input_slot,
        })
    }

    fn run(&mut self, argv: &Argv) -> Result<(), String> {
        done(Request::Run { argv: argv.clone() })
    }

    fn capture(&mut self, argv: &Argv, stdin: Option<usize>) -> Result<String, String> {
        text(Request::Capture {
            argv: argv.clone(),
            stdin,
        })
    }

    fn get(&mut self, path: &AbsolutePath) -> Result<String, String> {
        text(Request::Get { path: path.clone() })
    }

    fn runner_open(&mut self, grant: &Name) -> Result<u64, String> {
        match perform(Request::RunnerOpen {
            grant: grant.clone(),
        })? {
            Answer::Lease(lease) => Ok(lease),
            _ => Err("expected a lease from the target".into()),
        }
    }

    fn runner_put(
        &mut self,
        grant: &Name,
        lease: u64,
        container: Container,
        tree: AbsolutePath,
        to: AbsolutePath,
    ) -> Result<(), String> {
        done(Request::RunnerPut {
            grant: grant.clone(),
            lease,
            container,
            tree,
            to,
        })
    }

    fn runner_get(
        &mut self,
        grant: &Name,
        lease: u64,
        container: Container,
        from: AbsolutePath,
        to: AbsolutePath,
    ) -> Result<(), String> {
        done(Request::RunnerGet {
            grant: grant.clone(),
            lease,
            container,
            from,
            to,
        })
    }

    fn runner_run(
        &mut self,
        grant: &Name,
        lease: u64,
        container: Container,
        argv: Argv,
        timeout_seconds: Option<NonZeroU64>,
    ) -> Result<RunnerOutput, String> {
        let request = Request::RunnerRun {
            grant: grant.clone(),
            lease,
            container,
            argv,
            timeout_seconds,
        };
        match perform(request)? {
            Answer::Output(out) => Ok(out),
            _ => Err("expected command output from the target".into()),
        }
    }

    fn runner_close(&mut self, grant: &Name, lease: u64) -> Result<(), String> {
        done(Request::RunnerClose {
            grant: grant.clone(),
            lease,
        })
    }
}

fn run(size: usize) -> Output {
    let call = decode::<Invocation>(&receive(size)?)?;
    let body = lang::Body {
        file: &call.file,
        def: call.function.as_str(),
        keywords: &call.keywords,
    };
    let mut sandbox;
    let empty = BTreeMap::new();
    let (host, args) = match &call.context {
        Context::Job { caller, arguments } => {
            sandbox = Sandbox {
                caller: Some(caller),
            };
            (Host::Job(&mut sandbox), arguments.as_ref())
        }
        Context::Final { submissions } => {
            sandbox = Sandbox { caller: None };
            (Host::Final(&mut sandbox, submissions), &empty)
        }
    };
    lang::call(
        &body,
        host,
        args,
        &mut Sources,
        &call.args,
        Bounds::WORKFLOW,
    )
    .map_err(|problems| problems.to_string())
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn evaluate(size: usize) {
    // The host drops the instance at the last suspension.
    if let Err(error) = emit(&Message::Finished(run(size))) {
        let _ = emit(&Message::Finished(Err(error)));
    }
}
