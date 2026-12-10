//! The session with the gateway: how `sandboxd` opens it on the connection that its carrier gives,
//! and serves it once the gateway accepts its hello.
//!
//! A collect and a freeze, which may last, are served on threads of their own where one can
//! start, so that the session reads on meanwhile; any other request is served before the next
//! frame is read.

use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fmt, thread};

use carrier::Carried;
use schema::frame;
use schema::ir::GpuModel;
use schema::sandbox::{
    FromSandbox, Hello, HelloReply, MAX_HELLO_BYTES, ToSandbox, read_hello_reply,
};
use stdx::process::{self, Bound, Echo, Environment, Run, printed};
use stdx::{Context, unpoisoned};

use crate::commands::Commands;
use crate::files::{self, Puts};
use crate::model::{Model, Part};
use crate::ops::Ops;

type Reader = Box<dyn Read>;

type Writer = Box<dyn Write + Send>;

// A first query wakes the GPUs' driver, which takes seconds where nothing keeps it awake; past
// that, the start goes on without a fact that it can do without.
const GPUS_TIMEOUT: Duration = Duration::from_secs(10);

/// Opens the session on `carried`, a connection to the gateway at `at`, with a hello that names
/// `gpus`, and serves it until the gateway ends it. With `serve_ops` it also serves ops, and with
/// `serve_model` the model endpoint, both from before the first request. It fails, with the
/// gateway's reason, if the gateway refuses the session, having started nothing.
pub(crate) fn serve(
    (carried, at): (Carried, &dyn fmt::Display),
    gpus: Option<Vec<GpuModel>>,
    (serve_ops, serve_model): (bool, bool),
) -> Result<(), String> {
    let opening = format_args!("opening the session with the gateway at {at} failed");
    open(&carried, &hello(gpus)).context(opening)?;
    let writer = carried
        .try_clone()
        .context("cloning the connection to the gateway failed")?;
    let (reader, writer): (Reader, Writer) = (Box::new(carried), Box::new(writer));
    let sender = Sender(Arc::new(Mutex::new(writer)));
    let ops = Ops::default();
    if serve_ops {
        ops.serve(sender.clone()).context("serving ops failed")?;
    }
    let model = Model::default();
    if serve_model {
        let served = model.serve(sender.clone());
        served.context("serving the model endpoint failed")?;
    }
    let commands =
        Commands::start_reaping(sender.clone(), serve_ops).context("starting the reaper failed")?;
    let mut session = Session {
        sender,
        commands,
        ops,
        model,
        puts: Puts::default(),
    };
    let served = session.serve(&mut BufReader::new(reader));
    // The op in flight, the callers waiting their turns and the model requests in flight end as
    // `sandboxd` exits, which closes their connections.
    session.commands.kill_all();
    served.context("the session with the gateway failed")
}

/// The sandbox's GPUs, each by its model, as `nvidia-smi` names them within `GPUS_TIMEOUT`;
/// none where it isn't on `PATH`, fails, or names none.
pub(crate) fn gpus() -> Option<Vec<GpuModel>> {
    let mut nvidia_smi = process::command("nvidia-smi", Environment::Inherited);
    nvidia_smi.args(["--query-gpu=name", "--format=csv,noheader"]);
    let how = Run::new(Bound::Within(GPUS_TIMEOUT), Echo::Silent);
    let names = printed(process::run(&mut nvidia_smi, how).ok()?).ok()?;
    let gpus = names
        .lines()
        .map(|name| GpuModel::try_from(name.trim().to_owned()).ok());
    gpus.collect::<Option<Vec<_>>>()
        .filter(|gpus| !gpus.is_empty())
}

/// The hello that names `gpus`, unless their names would make it longer than `MAX_HELLO_BYTES`,
/// which the gateway would refuse.
fn hello(gpus: Option<Vec<GpuModel>>) -> Hello {
    let named = Hello { gpus };
    let fits = serde_json::to_vec(&named).is_ok_and(|json| json.len() <= MAX_HELLO_BYTES);
    if fits {
        return named;
    }
    Hello { gpus: None }
}

/// Says `hello` to the gateway at the other end of `carried`, and returns once its answer accepts
/// the session; or why not, saying what `it`, the gateway, did.
///
/// It waits for the answer as long as it takes: the gateway reads the hello only once the
/// sandbox's create has returned, which may be well after `sandboxd` connected. What bounds the
/// wait is the gateway's own deadline for the start, past which it closes the connection.
fn open(mut carried: &Carried, hello: &Hello) -> Result<(), String> {
    frame::write(&mut carried, hello, &[]).context("sending the hello failed")?;
    // Unbuffered, as a frame is read to its end and no further, so that the session's reads,
    // through a buffer of their own, start at the gateway's first request.
    let answer = read_hello_reply(&mut carried).context("reading its answer failed")?;
    match answer {
        Some(HelloReply::Accepted) => Ok(()),
        Some(HelloReply::Refused { message }) => Err(format!("it refused the session: {message}")),
        None => Err(
            "it closed the connection before it answered the hello: expected it to \
                     accept or refuse the session"
                .to_owned(),
        ),
    }
}

#[derive(Clone)]
/// Sends frames to the gateway, from any of the session's threads, each whole.
pub(crate) struct Sender(Arc<Mutex<Writer>>);

impl Sender {
    pub(crate) fn send(&self, message: &FromSandbox, body: &[u8]) -> io::Result<()> {
        let mut writer = unpoisoned(self.0.lock());
        frame::write(&mut *writer, message, body)
    }

    pub(crate) fn reply(&self, stream: u32, outcome: Result<(), String>) -> io::Result<()> {
        let message = match outcome {
            Ok(()) => FromSandbox::Done { stream },
            Err(message) => FromSandbox::Failed { stream, message },
        };
        self.send(&message, &[])
    }
}

struct Session {
    sender: Sender,
    commands: Commands,
    ops: Ops,
    model: Model,
    puts: Puts,
}

impl Session {
    fn serve(&mut self, reader: &mut impl Read) -> io::Result<()> {
        while let Some((message, body)) = frame::read(reader)? {
            self.handle(message, &body)?;
        }
        Ok(())
    }

    /// Acts on one request. A failed request is reported to the gateway; an error here means the
    /// session itself failed.
    fn handle(&mut self, message: ToSandbox, body: &[u8]) -> io::Result<()> {
        match message {
            ToSandbox::Put { stream, dir, root } => {
                self.puts.begin(&self.sender, stream, &dir, root)
            }
            ToSandbox::Entry { stream, entry } => self.puts.entry(&self.sender, stream, &entry),
            ToSandbox::Data { stream } => self.puts.data(&self.sender, stream, body),
            ToSandbox::End { stream } => self.puts.end(&self.sender, stream),
            ToSandbox::Start { stream, launch } => self.commands.start(stream, &launch),
            ToSandbox::Kill { stream, command } => {
                self.sender.reply(stream, self.commands.kill(command))
            }
            ToSandbox::Freeze { stream } => {
                let commands = self.commands.clone();
                self.aside("freeze", move |sender| {
                    sender.reply(stream, commands.freeze())
                })
            }
            ToSandbox::Collect { stream, path } => self.aside("collect", move |sender| {
                files::collect(sender, stream, Path::new(path.as_str()))
            }),
            ToSandbox::OpReply { op, reply } => self.ops.reply(op, reply),
            ToSandbox::ModelResponse {
                request,
                status,
                headers,
            } => self.model.part(request, Part::Head { status, headers }),
            ToSandbox::ModelData { request } => self.model.part(request, Part::Data(body.to_vec())),
            ToSandbox::ModelEnd { request, cut } => self.model.part(request, Part::End { cut }),
        }
    }

    /// Serves a request with `serve`, which replies to it, on a thread named `name`, or on this
    /// thread if that one can't start.
    fn aside(
        &self,
        name: &str,
        serve: impl FnOnce(&Sender) -> io::Result<()> + Clone + Send + 'static,
    ) -> io::Result<()> {
        let (sender, aside) = (self.sender.clone(), serve.clone());
        // The gateway writes some frames from threads of its own, beside its requests, each by its
        // deadline, and a frame this session doesn't read waits in the connection's buffers, then
        // in the gateway's write: so the session reads on while a tree goes out at the link's pace,
        // or while freezing waits for the killed processes to go, rather than make the gateway's
        // other writers wait that long, past their deadlines.
        let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
            // A write that fails has failed the connection, which the session's reads then see.
            let _ = aside(&sender);
        });
        match spawned {
            Ok(_) => Ok(()),
            // No thread starts while the sandbox's processes fill its limit, as a fork bomb's do,
            // yet freezing is what kills them, and collecting what keeps the run's record: so the
            // request is served here, holding the session's reads up meanwhile.
            Err(_) => serve(&self.sender),
        }
    }
}
