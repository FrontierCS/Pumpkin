//! One store per body. Only a step can execute guest instructions.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use lang::Label;
use schema::ir::Name;
use serde_json::Value;
use wasmi::errors::HostError;
use wasmi::{
    Caller, CompilationMode, Config, CustomFuelCosts, Engine, Error, Linker, Memory, Module, Store,
    StoreLimits, StoreLimitsBuilder, TypedFunc, TypedResumableCall as Call,
    TypedResumableCallHostTrap as Trap, TypedResumableCallOutOfFuel as Paused, Val,
};

use crate::wire::{Answer, Invocation, MESSAGE_BYTES, Message, Request, decode, encode};

/// Cumulative across every slice and target operation in a call.
pub const BODY_FUEL: u64 = 2_000_000_000;

type Sources = BTreeMap<Label, String>;

const SLICE: u64 = 12_500;
const EXHAUSTED: &str = "worker exhausted its fuel";
const OUTSIDE: &str = "worker message is outside its memory";
const TOO_LARGE: &str = "worker message exceeds its byte limit";

struct Interpreter {
    module: Module,
    linker: Linker<Host>,
}

impl Interpreter {
    fn load() -> Result<Self, String> {
        let wasm = include_bytes!(concat!(env!("OUT_DIR"), "/worker.wasm"));
        let mut config = Config::default();
        config
            .compilation_mode(CompilationMode::LazyTranslation)
            // A body must yield at the same places whether or not a previous
            // body caused Wasmi to translate this interpreter function.
            .fuel_cost(CustomFuelCosts {
                bytes_copied_per_fuel: 64,
                fuel_per_bytes_validated: 2,
                fuel_per_bytes_translated: 0,
            })
            .consume_fuel(true)
            .allow_start_fn(false)
            .set_max_recursion_depth(2048)
            .set_max_stack_height(1 << 20)
            .set_max_cached_stacks(2);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, wasm).map_err(error)?;
        let mut linker = Linker::new(&engine);
        linker.func_wrap("pumpkin", "read", read).map_err(error)?;
        linker.func_wrap("pumpkin", "send", send).map_err(error)?;
        Ok(Self { module, linker })
    }
}

pub struct Program<'s> {
    interpreter: &'static Interpreter,
    sources: &'s Sources,
}

impl<'s> Program<'s> {
    /// Load this build's interpreter with access to the checked sources.
    pub fn load(sources: &'s Sources) -> Result<Self, String> {
        static INTERPRETER: OnceLock<Result<Interpreter, String>> = OnceLock::new();
        let interpreter = INTERPRETER
            .get_or_init(Interpreter::load)
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(Self {
            interpreter,
            sources,
        })
    }

    pub fn start(&self, invocation: &Invocation<'_>, fuel: u64) -> Result<Body<'s>, String> {
        let input = encode(invocation)?;
        let Interpreter { module, linker } = self.interpreter;
        let size = i32::try_from(input.len()).map_err(error)?;
        // Trapping on growth failure would also turn a resumable fuel shortage into a trap.
        let limits = StoreLimitsBuilder::new()
            .memory_size(512 << 20)
            .memories(1)
            .instances(1)
            .tables(1)
            .table_elements(65_536)
            .build();
        let host = Host {
            limits,
            input: Some(input),
        };
        let mut store = Store::new(module.engine(), host);
        store.limiter(|host| &mut host.limits);
        let instance = linker
            .instantiate_and_start(&mut store, module)
            .map_err(error)?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or("worker has no memory")?;
        let evaluate = instance.get_typed_func(&store, "evaluate").map_err(error)?;
        Ok(Body {
            state: State {
                store,
                memory,
                fuel,
                sources: self.sources,
            },
            next: Next::Start(evaluate, size),
        })
    }
}

struct Host {
    limits: StoreLimits,
    input: Option<Vec<u8>>,
}

struct State<'s> {
    sources: &'s Sources,
    store: Store<Host>,
    memory: Memory,
    fuel: u64,
}

/// Dropping a body, including one awaiting an answer, abandons its interpreter.
pub struct Body<'s> {
    state: State<'s>,
    next: Next,
}

enum Next {
    Start(TypedFunc<i32, ()>, i32),
    Continue(Paused<()>),
    Answer(Trap<()>, i32),
}

pub enum Step<'s> {
    Compute(Body<'s>),
    Ask(Request, Waiting<'s>),
    Finished(Vec<(Name, Value)>),
}

pub struct Waiting<'s> {
    state: State<'s>,
    call: Trap<()>,
}

impl<'s> Waiting<'s> {
    pub fn resume(self, answer: &Result<Answer, String>) -> Result<Body<'s>, String> {
        self.reply(encode(answer)?)
    }

    fn reply(mut self, bytes: Vec<u8>) -> Result<Body<'s>, String> {
        let size = i32::try_from(bytes.len()).map_err(error)?;
        self.state.store.data_mut().input = Some(bytes);
        Ok(Body {
            state: self.state,
            next: Next::Answer(self.call, size),
        })
    }
}

impl<'s> Body<'s> {
    pub fn remaining_fuel(&self) -> u64 {
        self.state.fuel
    }

    pub fn step(self) -> Result<Step<'s>, String> {
        let Self { mut state, next } = self;
        // A single bulk memory operation can need more than a slice. Only charge fuel
        // actually spent, including across a suspension for a host reply.
        let required = match &next {
            Next::Continue(call) => call.required_fuel(),
            Next::Start(..) => 1,
            // Wasmi can charge a whole block before its first import.
            Next::Answer(..) => 0,
        };
        if required > state.fuel {
            return Err(EXHAUSTED.into());
        }
        let issued = SLICE.max(required).min(state.fuel);
        let store = &mut state.store;
        store.set_fuel(issued).map_err(error)?;
        let result = match next {
            Next::Start(evaluate, size) => evaluate.call_resumable(&mut *store, size),
            Next::Continue(call) => call.resume(&mut *store),
            Next::Answer(call, size) => call.resume(&mut *store, &[Val::I32(size)]),
        }
        .map_err(error)?;
        let left = store.get_fuel().map_err(error)?;
        let used = issued.checked_sub(left).ok_or("worker gained fuel")?;
        state.fuel -= used;
        match result {
            Call::OutOfFuel(call) => {
                if call.required_fuel() > state.fuel {
                    return Err(EXHAUSTED.into());
                }
                if used == 0 && call.required_fuel() <= issued {
                    return Err("worker made no progress with the requested fuel".into());
                }
                Ok(Step::Compute(Self {
                    state,
                    next: Next::Continue(call),
                }))
            }
            Call::HostTrap(call) => state.receive(call),
            Call::Finished(()) => Err("worker ended without a result".into()),
        }
    }
}

impl<'s> State<'s> {
    fn receive(self, call: Trap<()>) -> Result<Step<'s>, String> {
        let cause = call.host_error();
        let sent = cause.downcast_ref::<Sent>().ok_or_else(|| error(cause))?;
        let message = self.message(sent)?;
        let sources = self.sources;
        let waiting = Waiting { state: self, call };
        match message {
            Message::Source(label) => {
                let text = sources
                    .get(&label)
                    .ok_or_else(|| format!("`{label}` is outside the checked workflow"))?;
                if text.len() > MESSAGE_BYTES {
                    return Err("worker source exceeds its byte limit".into());
                }
                waiting.reply(text.as_bytes().to_vec()).map(Step::Compute)
            }
            Message::Target(request) => Ok(Step::Ask(request, waiting)),
            Message::Finished(output) => output.map(Step::Finished),
        }
    }

    fn message(&self, sent: &Sent) -> Result<Message, String> {
        if self.store.data().input.is_some() {
            return Err("worker did not consume its input".into());
        }
        let start = usize::try_from(sent.pointer).map_err(|_| OUTSIDE)?;
        let size = usize::try_from(sent.size).map_err(|_| TOO_LARGE)?;
        let bytes = self
            .memory
            .data(&self.store)
            .get(start..)
            .and_then(|tail| tail.get(..size))
            .ok_or(OUTSIDE)?;
        decode(bytes)
    }
}

fn read(mut caller: Caller<'_, Host>, pointer: i32, size: i32) -> Result<(), Error> {
    let input = caller
        .data_mut()
        .input
        .take()
        .ok_or_else(|| Error::new("worker read its input twice"))?;
    if usize::try_from(size).ok() != Some(input.len()) {
        return Err(Error::new("worker read the wrong input size"));
    }
    let start = usize::try_from(pointer).map_err(|_| Error::new(OUTSIDE))?;
    let memory = caller
        .get_export("memory")
        .and_then(wasmi::Extern::into_memory)
        .ok_or_else(|| Error::new("worker has no memory"))?;
    memory
        .write(&mut caller, start, &input)
        .map_err(|_| Error::new(OUTSIDE))
}

// The guest stays suspended until the host has decoded this message.
#[derive(Debug)]
struct Sent {
    pointer: i32,
    size: i32,
}

impl HostError for Sent {}

impl fmt::Display for Sent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("worker sent a message")
    }
}

fn send(pointer: i32, size: i32) -> Result<i32, Error> {
    Err(Error::host(Sent { pointer, size }))
}

fn error(error: impl fmt::Display) -> String {
    format!("executing workflow code: {error}")
}
