//! The simulated provider, `Sim`, which passes the suite that every provider passes
//! ([`suite`](test_support::suite)). Each sandbox is a thread of the test process.
//!
//! A sandbox says hello to the gateway as `sandboxd` does, dialing its socket at once, and keeps
//! its files in memory. The program of a command that a run starts in it scripts the command:
//! - `exit <code>`; `stall [<seconds>]` (the sandbox stops answering, and moves the clock there
//!   as it takes its next request);
//! - `crash` ends its container's session, and `where` prints its directory and environment;
//! - `print <words>` and `fill <n> <words>` (`n` `x`es first) leave their text as the command's
//!   stdout, and `list <dir>` leaves a listing of what was put under `dir`;
//! - `worker <code>` decodes its stdin's JSON byte array to stdout, or prints `absent` for no
//!   stdin and nothing for an empty file. It writes a diagnostic to stderr and exits with `code`;
//! - `judge <path> [<file>]` scores the payload put at `path` by its length, except `slow` (it
//!   never ends) and `large` (a result over its limit), and puts its result at `file` too, if
//!   named; with no payload it exits 1;
//! - `ops <step>...` plays its steps (`step`) in turn, one op at a time, and exits 0 after the
//!   last, or stalls at a `stall [<seconds>]` step as the `stall` program does; any other program
//!   runs until it is killed.
//!
//! On a simulated host ([`Sim::records`]), the provider and its sandboxes wait on the run's clock:
//! a create's deadline is the clock's, and a step's `sleep <seconds>` moves the clock on that far.
//!
//! A test chooses a fault by naming a sentinel, such as `HUNG`, as the sandboxd's path or, through
//! [`image`], as the image.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read as _;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{fs, io, iter};

use provider::{
    AssetDigest, AssetRef, Assets, CompanionDial, Console, Create, Created, Creator, HeldAsset,
    ImageRef, Listed, ListenDials, Listened, Listens, Meeting, Phase, Provider, PublishError,
    PublishedAsset, Ready, Reservation, Role, RunTag, SandboxId, SandboxdRef, Sweep, Undeleted,
    UnixTime,
};
use schema::frame;
use schema::ir::{
    AbsolutePath, Argv, AssetFiles, AssetPath, Container, CpuModel, Image, Mode, Name, Sha256Digest,
};
use schema::sandbox::op::{
    JobState, Last, LeaseStatusReply, OpCall, OpReply, SessionOp, StatusReply, TransferStatus,
};
use schema::sandbox::{
    Admission, Endpoint, Entry, ExitStatus, FromSandbox, HelloReply, Launch, PROTOCOL_VERSION,
    RESULT_MAX_BYTES, RegistrationGrant, RelativePath, Relayed, Root, SOCKET_NAME, SocketDial,
    ToSandbox, dir_mode, file_mode, log_dir, out_dir, pumpkin_dir, read_grant,
};
use schema::workflow::{Class, Offers, UsdPerHour};
use serde_json::{Map, Value, json};
use stdx::Deadline;
use stdx::time::{Clock as _, Machine};
use test_support::suite::{Locals, Subject};
use test_support::{edge, relayed};

use crate::host::SimTime;

/// A sandbox that never dials, and ends at once.
pub(crate) const MUTE: &str = "/sim/mute";

/// A sandbox that never dials, and lasts until it is deleted.
pub(crate) const HUNG: &str = "/sim/hung";
pub(crate) const HUNG_LAST: &str = "/sim/hung-last";
pub(crate) const HUNG_REFUSED: &str = "/sim/hung-refused";

/// A sandbox that never dials, and that its provider's list leaves out once it has ended.
pub(crate) const VANISHING: &str = "/sim/vanishing";

/// A sandbox that never dials, and whose provider's list fails while it exists.
pub(crate) const UNLISTABLE: &str = "/sim/unlistable";

/// A create that fails without naming the sandbox it made, which never dials.
pub(crate) const LOST: &str = "/sim/lost";
pub(crate) const LOST_REFUSED: &str = "/sim/lost-refused";

// A platform that declines to allocate the requested instance.
pub(crate) const UNCREATED: &str = "/sim/uncreated";

/// A create that takes two seconds of real time, or until its deadline if that comes first, in
/// which case it fails, leaving the sandbox for the run's list to find, which, where it listens,
/// ends itself as no gateway claims it. On a simulated host it lasts until its deadline.
pub(crate) const SLOW: &str = "/sim/slow";

// Far longer than a run takes to act on what its agent does as the create begins, or a `sandboxd`
// takes to dial, and far shorter than the startup of the providers whose tests use it.
const SLOW_CREATE: Duration = Duration::from_secs(2);

/// The class with a CPU model and a short startup.
pub(crate) const BRIEF: &str = "brief";

// Far longer than a simulated sandbox takes to start, so that a busy machine makes a start that
// succeeds wait longer, never fail.
const BRIEF_STARTUP: u64 = 1;

const AWAIT_POLL: Duration = Duration::from_millis(10);

// The file that each collected directory holds, unless a put wrote one of its name.
const COLLECTED: &str = "collected";

/// A `sandboxd` or an image that publishing fails on.
pub(crate) const UNPUBLISHED: &str = "/sim/unpublished";

/// A sandbox that every delete of fails.
pub(crate) const UNDELETABLE: &str = "/sim/undeletable";

/// A sandbox whose first delete fails, and the next deletes it, as a provider's API may fail a
/// call once.
pub(crate) const REFUSED_ONCE: &str = "/sim/refused-once";

/// A sandbox where a process changes `out` until a freeze kills it, so that a collect of `out`
/// before the freeze fails, as `sandboxd`'s of a tree that changes as it is collected does.
pub(crate) const SCRIBBLED: &str = "/sim/scribbled";

/// A sandbox where a process outlives every freeze, which fails, as `sandboxd`'s does when a kill
/// fails.
pub(crate) const UNFREEZABLE: &str = "/sim/unfreezable";

/// A sandbox whose delete waits until each other sandbox of its run is deleted, and no other
/// delete is under way, as a platform may finish a delete that began later first.
pub(crate) const LAST: &str = "/sim/last";

/// A sandbox whose delete waits as a `LAST` one's does, then fails, as an `UNDELETABLE` one's does.
pub(crate) const UNDELETABLE_LAST: &str = "/sim/undeletable-last";

// How long a delete of a `LAST` sandbox waits before the test fails instead of hanging.
const LAST_WAITS: Duration = Duration::from_secs(60);

// How long a held set-up waits for the others before the test fails instead of hanging.
const SET_UP_WAITS: Duration = Duration::from_secs(60);

// How long a container waits for its turn to meet the gateway before the test fails instead of
// hanging.
const TURN_WAITS: Duration = Duration::from_secs(60);

// A platform's sandbox ends some time after it is told to, so a delete that doesn't wait for its
// end returns while it runs, which the suite then sees (`Subject::held`): far longer than the
// suite takes to look after a delete returns, and far shorter than any test's bounds.
const ENDING: Duration = Duration::from_millis(100);

/// A simulated provider, whose clones from [`Subject::connect`] share its sandboxes.
pub(crate) struct Sim {
    platform: &'static str,
    ready: Ready,
    // `Provider`'s methods take `&self`, and it is `Sync`, so what they change is behind a lock,
    // which each instance that `Subject::connect` makes shares, as a platform's instances share
    // its sandboxes.
    state: Arc<Mutex<State>>,
    set_ups: Option<Arc<SetUps>>,
    once_logged: Option<OnceLogged>,
    // How long each step of a create takes, if any time.
    step: Option<Duration>,
    listens: bool,
    // The sandbox, by its name in its run, and its container, whose session ends once it is set up.
    brief: Option<(&'static str, &'static str)>,
    // The turns in which the containers of a sandbox that holds companions meet the gateway.
    turns: Option<&'static [(&'static str, u64)]>,
    // The companion that serves a certificate which the gateway didn't issue.
    impostor: Option<&'static str>,
    // The companion at whose set-up `main`'s session ends.
    ends_main: Option<&'static str>,
    publishes_assets: bool,
    unheld: Option<&'static str>,
}

// What is called once the run log holds each part in a line.
type OnceLogged = (&'static [&'static str], Arc<dyn Fn() + Send + Sync>);

/// Holds the end of the first put of each sandbox until the first `sandboxes_count` sandboxes have
/// each sent theirs whole. Then it calls `then` once, and none of them is answered.
struct SetUps {
    sandboxes_count: usize,
    put_count: Mutex<usize>,
    then: Box<dyn Fn() + Send + Sync>,
}

impl SetUps {
    // Whether it held this put, one of the first `sandboxes_count`.
    fn pass(&self) -> bool {
        let mut put_count = stdx::unpoisoned(self.put_count.lock());
        *put_count += 1;
        if *put_count > self.sandboxes_count {
            return false;
        }
        if *put_count == self.sandboxes_count {
            // Under the lock, so that no sandbox is answered before `then` has returned.
            (self.then)();
        }
        let waited = Deadline::after(SET_UP_WAITS);
        while *put_count < self.sandboxes_count {
            drop(put_count);
            assert!(
                waited.remaining().is_some(),
                "a set-up waited {SET_UP_WAITS:?} for the other sandboxes' set-ups: expected the \
                 run to start {} sandboxes",
                self.sandboxes_count
            );
            thread::sleep(AWAIT_POLL);
            put_count = stdx::unpoisoned(self.put_count.lock());
        }
        true
    }
}

struct State {
    next: u64,
    sandboxes: BTreeMap<String, Sandbox>,
    deleted: Vec<Deleted>,
    deleting: usize,
    modes: Vec<u32>,
    models: Vec<bool>,
    classes: Vec<Name>,
    /// Each create's sandbox, by its name, and its hard end.
    hard_ends: Vec<(String, UnixTime)>,
    published: Vec<String>,
    cpus: u64,
    reserved: Vec<Reserved>,
    /// What each create was given of each companion, by the sandbox's id.
    companions: Vec<String>,
    assets: Vec<String>,
    /// The record of the run whose sandboxes these are, once `Sim::records` names it.
    record: Option<PathBuf>,
    /// The run's clock, on a simulated host.
    time: Option<SimTime>,
    /// What each call does as it returns, in the order given, each once.
    returning: Vec<(Call, Returns)>,
}

// A call scripted and never made means that the run never reached the order its test forces.
impl Drop for State {
    fn drop(&mut self) {
        if !thread::panicking() {
            assert!(
                self.returning.is_empty(),
                "a create or delete that the test scripted never returned: expected the run to \
                 make it"
            );
        }
    }
}

/// A create or a delete of a sandbox, by the sandbox's name in its run, such as `job-0`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Call {
    Create(&'static str),
    Delete(&'static str),
}

/// What a call does before it returns, as the machine may hold or slow the thread that makes it.
#[derive(Clone, Copy)]
pub(crate) enum Returns {
    /// Waits until the run log holds this in a line.
    OnceLogged(&'static str),
    /// Moves the clock to this time.
    At(Duration),
    /// Returns, and moves the clock to this time once the start that made a create has begun to
    /// look for its sandbox: once it has read the clock to tell when the create returned, and
    /// then to time its looks.
    Looking(Duration),
    /// As `Looking`, once the run log also holds this in a line.
    LookingOnceLogged(Duration, &'static str),
}

struct Reserved {
    run: RunTag,
    roles: Vec<(Name, NonZeroU32)>,
    cpus: u64,
    live: Weak<()>,
}

struct Sandbox {
    run: RunTag,
    // Its name in its run.
    name: String,
    refusals: u32,
    last: bool,
    listing: Listing,
    // Shared with the sandbox's thread, which prints to its console and hands over its
    // connection.
    shared: Arc<Mutex<Status>>,
    thread: JoinHandle<()>,
    companions: Vec<Beside>,
}

// A companion's thread, with what it shares with it, as `main`'s does.
type Beside = (Arc<Mutex<Status>>, JoinHandle<()>);

impl Sandbox {
    fn of(&self, run: &RunTag) -> bool {
        self.run.as_str() == run.as_str()
    }

    fn ended(&self) -> bool {
        let status = status(&self.shared);
        let gone = status.ends.as_ref().is_some_and(|turns| turns.gone());
        gone || (self.thread.is_finished() && !status.stalled)
    }
}

struct Deleted {
    id: String,
    run: RunTag,
    shared: Weak<Mutex<Status>>,
}

enum Listing {
    Shown,
    LeftOutOnceEnded,
    Failing,
}

#[derive(Default)]
struct Status {
    console: String,
    connection: Option<Wire>,
    stalled: bool,
    // Where a stalled sandbox moves the clock to as it takes its next request.
    stall_to: Option<Duration>,
    deleted: bool,
    freezing: Freezing,
    // Whether its session ends once its first put is answered.
    brief: bool,
    record: Option<PathBuf>,
    time: Option<SimTime>,
    // Taken by the sandbox's first put.
    set_ups: Option<Arc<SetUps>>,
    // Its turn to meet the gateway, which its first request ends.
    turn: Option<Turn>,
    // Its sandbox's turns, one of which may end the sandbox, as its provider lists it.
    ends: Option<Arc<Turns>>,
}

/// What a sandbox's freeze meets.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Freezing {
    /// Processes that it kills, none of which change what is collected.
    #[default]
    Killed,
    /// A process that changes `out` until it is killed (`SCRIBBLED`).
    Scribbler,
    /// A process that it fails to kill (`UNFREEZABLE`).
    Unkillable,
}

impl Freezing {
    /// The answer to a freeze on `stream`, and whether the sandbox is frozen by it.
    fn freeze(self, stream: u32) -> (FromSandbox, bool) {
        if self == Self::Unkillable {
            let message = "the sandbox's processes couldn't be killed: Operation not permitted \
                           (os error 1)"
                .to_owned();
            return (FromSandbox::Failed { stream, message }, false);
        }
        (FromSandbox::Done { stream }, true)
    }

    /// Whether the tree at `path` changes as it is collected, unless the sandbox is `frozen`.
    fn changes(self, path: &AbsolutePath, frozen: bool) -> bool {
        self == Self::Scribbler && !frozen && *path == pumpkin_dir().join(&out_dir())
    }
}

impl Status {
    fn new(record: Option<PathBuf>, time: Option<SimTime>) -> Self {
        Self {
            record,
            time,
            ..Self::default()
        }
    }
}

impl Sim {
    pub(crate) fn new() -> Self {
        // Far longer than a thread takes to start and dial, so that a busy machine makes a start
        // wait longer, never fail.
        Self::with_startup(30)
    }

    pub(crate) fn with_startup(seconds: u64) -> Self {
        Self {
            platform: "sim",
            ready: ready(NonZeroU64::new(seconds).unwrap()),
            state: Arc::new(Mutex::new(State {
                next: 1,
                sandboxes: BTreeMap::new(),
                deleted: Vec::new(),
                deleting: 0,
                modes: Vec::new(),
                models: Vec::new(),
                classes: Vec::new(),
                hard_ends: Vec::new(),
                published: Vec::new(),
                cpus: 1 << 10,
                reserved: Vec::new(),
                companions: Vec::new(),
                assets: Vec::new(),
                record: None,
                time: None,
                returning: Vec::new(),
            })),
            set_ups: None,
            once_logged: None,
            step: None,
            listens: false,
            brief: None,
            turns: None,
            impostor: None,
            ends_main: None,
            publishes_assets: false,
            unheld: None,
        }
    }

    /// Makes each create take `step` three times: before it makes its sandbox, as it makes it, and
    /// after. On a simulated host, it moves the clock, as a `sleep` step does.
    #[must_use]
    pub(crate) fn taking(mut self, step: Duration) -> Self {
        self.step = Some(step);
        self
    }

    pub(crate) fn priced(mut self, usd_per_hour: f64) -> Self {
        let sim = Name::try_from("sim".to_owned()).unwrap();
        let class = self.ready.classes.get_mut(&sim).unwrap();
        class.usd_per_hour = Some(UsdPerHour::try_from(usd_per_hour).unwrap());
        self
    }

    /// Makes `call`, the first time it is made, do as `returns` says before it returns, after what
    /// is given for it before.
    #[must_use]
    pub(crate) fn returning(self, call: Call, returns: Returns) -> Self {
        self.state().returning.push((call, returns));
        self
    }

    // Does what each call that `made` matches is to do as it returns.
    fn returned(&self, made: impl Fn(Call) -> bool) {
        let mut state = self.state();
        let (record, time) = (state.record.clone(), state.time.clone());
        let returns: Vec<Returns> = (state.returning)
            .extract_if(.., |(call, _)| made(*call))
            .map(|(_, returns)| returns)
            .collect();
        drop(state);
        for returns in returns {
            match (returns, &time) {
                (Returns::OnceLogged(part), _) => logged(record.as_ref().unwrap(), part),
                (Returns::At(at), Some(time)) => time.move_to(at),
                (Returns::Looking(at), Some(time)) => time.moving_after_reads(2, None, at),
                (Returns::LookingOnceLogged(at, part), Some(time)) => {
                    time.moving_after_reads(2, Some(part), at);
                }
                (Returns::At(_) | Returns::Looking(_) | Returns::LookingOnceLogged(..), None) => {
                    panic!("a call moves the clock only on a simulated host")
                }
            }
        }
    }

    /// Holds the set-ups of the first `sandboxes_count` sandboxes until each has sent its put
    /// whole, then calls `then`, and leaves them unanswered.
    pub(crate) fn holding_set_ups(
        mut self,
        sandboxes_count: usize,
        then: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.set_ups = Some(Arc::new(SetUps {
            sandboxes_count,
            put_count: Mutex::new(0),
            then: Box::new(then),
        }));
        self
    }

    /// Calls `then` once the run log holds each of `logged` in a line, as the machine may run
    /// another thread only once the loop has recorded what the threads before it reported.
    pub(crate) fn once_logged(
        mut self,
        logged: &'static [&'static str],
        then: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.once_logged = Some((logged, Arc::new(then)));
        self
    }

    /// Returns a function that ends the session of the sandbox `id`, as a sandbox that crashes
    /// closes its connection.
    pub(crate) fn crashing(&self, id: &'static str) -> impl Fn() + Send + Sync + 'static {
        let state = Arc::clone(&self.state);
        move || {
            let state = stdx::unpoisoned(state.lock());
            if let Some(connection) = status(&state.sandboxes[id].shared).connection.take() {
                let _ = connection.shutdown(Shutdown::Both);
            }
        }
    }

    /// Names `record` as the record of the run whose sandboxes it creates, whose log `await_log`
    /// reads, and `time` as the simulated host's clock that it and its sandboxes wait on, if the
    /// run's host is one.
    pub(crate) fn records(&self, record: &Path, time: Option<SimTime>) {
        let mut state = self.state();
        state.record = Some(record.to_owned());
        state.time = time;
        if let Some((parts, then)) = self.once_logged.clone() {
            let record = record.to_owned();
            thread::spawn(move || {
                for part in parts {
                    logged(&record, part);
                }
                then();
            });
        }
    }

    // Ends, as `ending_main_at_set_up` says, `main`'s session of each sandbox of `run` whose
    // companion has stalled at its set-up, then the companion's. Returns their ids.
    fn end_mains(&self, run: &RunTag) -> BTreeSet<String> {
        let state = self.state();
        let Some(time) = state.time.clone().filter(|_| self.ends_main.is_some()) else {
            return BTreeSet::new();
        };
        let stalled = |(shared, _): &&Beside| {
            let status = status(shared);
            status.stalled && status.stall_to.is_some_and(|to| time.now() >= to)
        };
        let ending: Vec<_> = (state.sandboxes.iter())
            .filter(|(_, sandbox)| sandbox.of(run))
            .filter_map(|(id, sandbox)| {
                let (companion, _) = sandbox.companions.iter().find(stalled)?;
                let main = status(&sandbox.shared).connection.take()?;
                Some((id.clone(), main, status(companion).connection.take()?))
            })
            .collect();
        drop(state);
        let mut ended = BTreeSet::new();
        for (id, mut main, companion) in ending {
            // The gateway ends the session, and closes it, which the edge passes on only then. Were
            // `main` to close first, the edge would close its side at once.
            let _ = frame::write(&mut main, &FromSandbox::Done { stream: u32::MAX }, &[]);
            while main.read(&mut [0; 64]).is_ok_and(|read| read > 0) {}
            time.reach(Duration::from_secs(2));
            let _ = companion.shutdown(Shutdown::Both);
            ended.insert(id);
        }
        ended
    }

    fn holds(&self, create: &Create) -> Result<(), String> {
        let reserved = (self.state().reserved.iter()).any(|reserved| {
            reserved.live.strong_count() > 0
                && reserved.run.as_str() == create.run.as_str()
                && (reserved.roles.iter()).any(|(role, instances)| {
                    *role == create.role.name && create.instance < instances.get()
                })
        });
        if reserved {
            return Ok(());
        }
        Err(format!(
            "run {} holds no simulated CPUs for instance {} of role `{}`: reserve them before its \
             creates",
            create.run.as_str(),
            create.instance,
            create.role.name
        ))
    }

    #[must_use]
    /// Makes its sandboxes listen, as [`Meeting::Listen`] has them do, on the loopback behind the
    /// stand-in edge ([`test_support::edge`]). Each admits the first peer that presents its grant,
    /// and opens its session with it, as `sandboxd` does.
    pub(crate) fn listening(self) -> Self {
        Self {
            listens: true,
            ..self
        }
    }

    #[must_use]
    /// Makes the session of `container` of the sandbox named `sandbox` in its run end once its
    /// set-up is answered, as a crash then would.
    pub(crate) fn ending_once_set_up(self, sandbox: &'static str, container: &'static str) -> Self {
        Self {
            brief: Some((sandbox, container)),
            ..self
        }
    }

    #[must_use]
    /// Makes each class hold companions, as many as a role declares. A sandbox that listens runs
    /// each on a thread of its own, with files of its own, behind the stand-in relay
    /// ([`relayed`]).
    pub(crate) fn offering_companions(mut self) -> Self {
        for class in self.ready.classes.values_mut() {
            class.offers.companions = true;
        }
        self
    }

    #[must_use]
    /// Makes each class hold assets, though the provider publishes none.
    pub(crate) fn offering_assets(mut self) -> Self {
        for class in self.ready.classes.values_mut() {
            class.offers.assets = true;
        }
        self
    }

    #[must_use]
    pub(crate) fn holding_assets(self) -> Self {
        Self {
            publishes_assets: true,
            ..self.offering_assets()
        }
    }

    #[must_use]
    pub(crate) fn holding_no_asset_at(self, path: &'static str) -> Self {
        Self {
            unheld: Some(path),
            ..self.holding_assets()
        }
    }

    #[must_use]
    /// Makes the containers of each sandbox that holds companions meet the gateway in `turns`.
    /// Each says its hello once the one before it has taken its first request. It moves the clock
    /// to its seconds first. A container without a turn never says hello.
    pub(crate) fn meeting_in_turn(self, turns: &'static [(&'static str, u64)]) -> Self {
        Self {
            turns: Some(turns),
            ..self
        }
    }

    #[must_use]
    /// Makes the companion `name` serve a certificate that the gateway didn't issue, as a
    /// container that took its place would. It serves it at its turn, which then ends.
    pub(crate) fn impostor(self, name: &'static str) -> Self {
        Self {
            impostor: Some(name),
            ..self
        }
    }

    #[must_use]
    /// Makes `main`'s session end while `companion` is between its hello and its set-up. The
    /// companion's first request moves the clock to 1 s, and goes unanswered. The next list has
    /// `main` break the protocol, for which the gateway ends its session. Once the gateway has
    /// closed it, the list moves the clock to 2 s, ends `companion`'s, and finds the sandbox ended.
    pub(crate) fn ending_main_at_set_up(self, companion: &'static str) -> Self {
        Self {
            ends_main: Some(companion),
            ..self
        }
    }

    #[must_use]
    /// Names the platform, which prefixes the references that it publishes and the only ones it
    /// takes.
    pub(crate) fn named(self, platform: &'static str) -> Self {
        Self { platform, ..self }
    }

    #[must_use]
    /// Sets the simulated CPUs that reservations share, 1024 at first.
    pub(crate) fn with_cpus(self, cpus: u64) -> Self {
        self.state().cpus = cpus;
        self
    }

    #[must_use]
    pub(crate) fn offering_memory(mut self, memory_bytes: u64) -> Self {
        for class in self.ready.classes.values_mut() {
            class.offers.memory_bytes = NonZeroU64::new(memory_bytes).unwrap();
        }
        self
    }

    /// The mode of the sockets directory at each create that met by a socket.
    pub(crate) fn modes(&self) -> Vec<u32> {
        self.state().modes.clone()
    }

    pub(crate) fn models(&self) -> Vec<bool> {
        self.state().models.clone()
    }

    pub(crate) fn classes(&self) -> Vec<Name> {
        self.state().classes.clone()
    }

    pub(crate) fn hard_ends(&self) -> Vec<(String, UnixTime)> {
        self.state().hard_ends.clone()
    }

    pub(crate) fn published(&self) -> Vec<String> {
        self.state().published.clone()
    }

    pub(crate) fn companions(&self) -> Vec<String> {
        self.state().companions.clone()
    }

    pub(crate) fn held_assets(&self) -> Vec<String> {
        self.state().assets.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        stdx::unpoisoned(self.state.lock())
    }

    fn own<'r>(&self, what: &str, reference: &'r str) -> Result<&'r str, String> {
        let rest = (reference.strip_prefix(self.platform)).and_then(|rest| rest.strip_prefix(':'));
        rest.ok_or_else(|| {
            format!(
                "{what} `{reference}` is no reference of platform `{}`: name one that its \
                 provider published",
                self.platform
            )
        })
    }
}

fn ready(startup_seconds: NonZeroU64) -> Ready {
    let class = |name: &str, startup_seconds, cpu_model| {
        let offers = Offers {
            cpu_millis: NonZeroU64::new(1 << 20).unwrap(),
            memory_bytes: NonZeroU64::new(1 << 50).unwrap(),
            gpu: None,
            cpu_features: BTreeSet::new(),
            cpu_model,
            companions: false,
            assets: false,
        };
        let class = Class {
            offers,
            startup_seconds,
            usd_per_hour: None,
        };
        (Name::try_from(name.to_owned()).unwrap(), class)
    };
    let model = Some(CpuModel::try_from(BRIEF.to_owned()).unwrap());
    let brief = NonZeroU64::new(BRIEF_STARTUP).unwrap();
    Ready {
        report: json!({ "provider": "sim" }),
        classes: BTreeMap::from([
            class("sim", startup_seconds, None),
            class(BRIEF, brief, model),
        ]),
    }
}

impl Sweep for Sim {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        let (mut deleted, mut failures) = (Vec::new(), Vec::new());
        let mut state = self.state();
        let named = |id: &str| ids.iter().any(|ours| ours.as_str() == id);
        let waits = |state: &State| {
            let last = (state.sandboxes.iter()).any(|(id, sandbox)| named(id) && sandbox.last);
            let others =
                (state.sandboxes.iter()).any(|(id, sandbox)| sandbox.of(run) && !named(id));
            last && (others || state.deleting > 0)
        };
        let waited = Deadline::after(LAST_WAITS);
        while waits(&state) {
            drop(state);
            assert!(
                waited.remaining().is_some(),
                "a delete of a `LAST` sandbox waited {LAST_WAITS:?} for the run's others: expected \
                 the test to delete each"
            );
            thread::sleep(AWAIT_POLL);
            state = self.state();
        }
        state.deleting += 1;
        let deleting: Vec<String> = (ids.iter())
            .filter_map(|id| state.sandboxes.get(id.as_str()))
            .filter(|sandbox| sandbox.of(run))
            .map(|sandbox| sandbox.name.clone())
            .collect();
        for sandbox_id in ids {
            let id = sandbox_id.as_str();
            let found = state.sandboxes.get_mut(id);
            match found.map(|sandbox| (sandbox.of(run), sandbox.refusals > 0, sandbox)) {
                None => {}
                Some((false, _, _)) => failures.push((
                    sandbox_id.clone(),
                    format!(
                        "{id} is another run's sandbox, not run {}'s, so the simulated provider \
                         left it: name only the run's own",
                        run.as_str()
                    ),
                )),
                Some((true, true, sandbox)) => {
                    if sandbox.refusals != u32::MAX {
                        sandbox.refusals -= 1;
                    }
                    failures.push((
                        sandbox_id.clone(),
                        format!(
                            "{id} can't be deleted by the simulated provider: create one with \
                             another `sandboxd`"
                        ),
                    ));
                }
                Some((true, false, _)) => deleted.extend(state.sandboxes.remove_entry(id)),
            }
        }
        state
            .deleted
            .extend(deleted.iter().map(|(id, sandbox)| Deleted {
                id: id.clone(),
                run: sandbox.run.clone(),
                shared: Arc::downgrade(&sandbox.shared),
            }));
        // Each thread ends once told, and joining it waits for nothing the lock holds.
        drop(state);
        for (_, sandbox) in deleted {
            stop(sandbox);
        }
        self.state().deleting -= 1;
        self.returned(
            |call| matches!(call, Call::Delete(name) if deleting.iter().any(|named| named == name)),
        );
        Undeleted::of(failures)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        let ended_mains = self.end_mains(run);
        let state = self.state();
        let ours = (state.sandboxes.iter()).filter(|(_, sandbox)| sandbox.of(run));
        let mut listed = Vec::new();
        for (id, sandbox) in ours {
            let ended = sandbox.ended() || ended_mains.contains(id);
            match sandbox.listing {
                Listing::Failing => {
                    return Err(format!(
                        "the simulated list failed while {id} lasts: delete it, or create one \
                         with another `sandboxd`"
                    ));
                }
                Listing::LeftOutOnceEnded if ended => {}
                Listing::Shown | Listing::LeftOutOnceEnded => listed.push(Listed {
                    id: SandboxId::from(id.clone()),
                    ended,
                }),
            }
        }
        Ok(listed)
    }
}

impl Provider for Sim {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, run: &RunTag, phases: &[Vec<Role>]) -> Result<Reservation, String> {
        let needed = needed(phases);
        let mut roles: Vec<(Name, NonZeroU32)> = phases
            .iter()
            .flatten()
            .map(|role| (role.name.clone(), role.instances))
            .collect();
        roles.sort();
        let count = roles.len();
        roles.dedup_by(|(a, _), (b, _)| a == b);
        assert!(roles.len() == count, "a role is in more than one phase");
        let mut state = self.state();
        state
            .reserved
            .retain(|reserved| reserved.live.strong_count() > 0);
        let held: u64 = state.reserved.iter().map(|reserved| reserved.cpus).sum();
        if held.saturating_add(needed) > state.cpus {
            return Err(format!(
                "the run needs {needed} simulated CPUs, and {held} of the {} are held: run it \
                 once others end",
                state.cpus
            ));
        }
        let live = Arc::new(());
        state.reserved.push(Reserved {
            run: run.clone(),
            roles,
            cpus: needed,
            live: Arc::downgrade(&live),
        });
        Ok(Reservation::new(live))
    }

    fn fits(&self, phases: &[Vec<Role>]) -> Result<(), String> {
        let (needed, cpus) = (needed(phases), self.state().cpus);
        if needed > cpus {
            return Err(format!(
                "the run needs {needed} simulated CPUs, and it has {cpus}: need fewer"
            ));
        }
        Ok(())
    }

    fn publish_image(
        &self,
        image: &Image,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        if *image == self::image(UNPUBLISHED) {
            return Err(format!(
                "{image} can't be published by the simulated provider: name another image"
            )
            .into());
        }
        self.state().published.push(format!("image {image}"));
        Ok(ImageRef::from(format!("{}:{image}", self.platform)))
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        if path.as_os_str() == UNPUBLISHED {
            return Err(format!(
                "{UNPUBLISHED} can't be published by the simulated provider: name another path"
            )
            .into());
        }
        let path = path.display();
        self.state().published.push(format!("sandboxd {path}"));
        Ok(SandboxdRef::from(format!("{}:{path}", self.platform)))
    }

    fn meeting(&self) -> Meeting<'_> {
        if self.listens {
            Meeting::Listen(self)
        } else {
            Meeting::Local(self)
        }
    }

    fn assets(&self) -> Option<&dyn Assets> {
        self.publishes_assets.then_some(self)
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        self.console_of(run, id)
    }
}

fn needed(phases: &[Vec<Role>]) -> u64 {
    let needs = |phase: &Vec<Role>| -> u64 {
        (phase.iter())
            .map(|role| {
                let cpus = role.resources.cpu_millis.get().div_ceil(1000);
                cpus * u64::from(role.instances.get())
            })
            .sum()
    };
    // A phase starts only once the one before has ended, so the run holds the most of any.
    phases.iter().map(needs).max().unwrap_or(0)
}

impl Assets for Sim {
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        if self.unheld == Some(path.as_str()) {
            return Err(format!(
                "its sandboxes hold none at `{path}`: hold it elsewhere"
            ));
        }
        Ok(())
    }

    fn publish_asset(
        &self,
        _run: &RunTag,
        digest: &AssetDigest,
        files: &AssetFiles,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError> {
        let paths: Vec<&str> = (files.as_slice().iter())
            .map(|file| file.path.as_str())
            .collect();
        (self.state().published).push(format!("asset {digest}: {}", paths.join(", ")));
        Ok(PublishedAsset {
            reference: AssetRef::from(format!("{}:asset:{digest}", self.platform)),
            fetched: true,
        })
    }
}

impl Sim {
    fn held(&self, create: &Create) -> Result<(), String> {
        for HeldAsset { path, reference } in &create.assets {
            let reference = self.own("the asset", reference.as_str())?;
            let held = format!("{} holds {reference} at {path}", create.name);
            self.state().assets.push(held);
        }
        Ok(())
    }
}

impl Creator<SocketDial> for Sim {
    fn create(&self, create: &Create, dial: SocketDial) -> Result<Created, String> {
        self.held(create)?;
        let meets = Meets::Dials(dial.dir.join(SOCKET_NAME));
        let created = self.timed(|| self.made(create, meets, Vec::new()))?;
        self.returned(|call| matches!(call, Call::Create(name) if name == create.name.as_str()));
        Ok(created)
    }
}

impl Creator<ListenDials, Listened> for Sim {
    fn create(&self, create: &Create, dials: ListenDials) -> Result<Listened, String> {
        self.held(create)?;
        let ListenDials { main, companions } = dials;
        let behind_edge = |listener: &TcpListener| {
            let port = edge::front(listener.local_addr().unwrap());
            Endpoint::new(edge::NAME.to_owned(), port).unwrap()
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let main_endpoint = behind_edge(&listener);
        // Each companion listens where only the sandbox's relay reaches it.
        let beside: Vec<(TcpListener, CompanionDial)> = (companions.into_iter())
            .map(|dial| (TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(), dial))
            .collect();
        let relay = (!beside.is_empty()).then(|| {
            let listening = (beside.iter())
                .map(|(listener, dial)| (dial.name.clone(), listener.local_addr().unwrap()));
            let relay = relayed::relay(listening.collect());
            let port = edge::front(relay.address);
            Endpoint::new(edge::NAME.to_owned(), port).unwrap()
        });
        let meets = Meets::Listens(listener, main.grant);
        let created = self.timed(|| self.made(create, meets, beside))?;
        self.returned(|call| matches!(call, Call::Create(name) if name == create.name.as_str()));
        Ok(Listened {
            created,
            main: main_endpoint,
            relay,
        })
    }
}

impl Listens for Sim {
    fn publish_companion_images(
        &self,
        images: &[Image],
        sandboxd: &SandboxdRef,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<Vec<ImageRef>, PublishError> {
        self.own("the `sandboxd`", sandboxd.as_str())?;
        let mut state = self.state();
        let published = images.iter().map(|image| {
            state.published.push(format!("companion's image {image}"));
            ImageRef::from(format!("{}:{COMPANION}{image}", self.platform))
        });
        Ok(published.collect())
    }
}

// What marks the reference of an image that was published as a companion's.
const COMPANION: &str = "companion:";

impl Sim {
    // Times `sandbox`, the making of a sandbox, as the create's one phase, amid its steps.
    fn timed(
        &self,
        sandbox: impl FnOnce() -> Result<SandboxId, String>,
    ) -> Result<Created, String> {
        let called = self.now();
        self.took();
        let began = self.now();
        self.took();
        let made = sandbox();
        let ended = self.now();
        self.took();
        // The one phase that it times: its making of the sandbox.
        let phase = Phase {
            name: "make".to_owned(),
            began: began.checked_sub(called).unwrap(),
            took: ended.checked_sub(began).unwrap(),
        };
        made.map(|id| Created {
            id,
            phases: vec![phase],
        })
    }

    // The time now, by the run's clock on a simulated host, and else by the machine's.
    fn now(&self) -> Duration {
        let time = self.state().time.clone();
        time.map_or_else(|| Machine.now(), |time| time.now())
    }

    // Takes a step of a create's time, if it takes any.
    fn took(&self) {
        let Some(step) = self.step else {
            return;
        };
        let time = self.state().time.clone();
        match time {
            Some(time) => time.reach(time.now() + step),
            None => thread::sleep(step),
        }
    }

    // A sandbox, a thread of this process, ends with it, so the hard end needs nothing more; and
    // the name needs no use, as each sandbox is created once. Each of `beside` is a companion
    // that it holds, with where it listens.
    fn made(
        &self,
        create: &Create,
        meets: Meets,
        beside: Vec<(TcpListener, CompanionDial)>,
    ) -> Result<SandboxId, String> {
        let by = self.by(create);
        if by.passed() {
            let passed =
                "the simulated create's deadline had passed: expected time left to make it";
            return Err(passed.to_owned());
        }
        self.holds(create)?;
        let path = self.own("the `sandboxd`", create.sandboxd.as_str())?;
        let digest = self.own("the image", create.image.as_str())?;
        if digest == image(UNCREATED).as_str() {
            return Err("the platform declined to create this sandbox".to_owned());
        }
        let Faults {
            made,
            dialing,
            listing,
            refusals,
            last,
            freezing,
        } = Faults::of(|fault: &str| path == fault || digest == image(fault).as_str());
        let (mute, hung) = dialing.silent();
        let hello = json!({ "version": PROTOCOL_VERSION });
        let mode = meets.mode();
        let fresh = self.fresh(create.name.as_str(), !beside.is_empty());
        let (given, companions) = self.accompanied(beside, &hello, &fresh)?;
        let shared = fresh("main");
        // Before its thread starts, so that the console shows it once the create returns, however
        // late the thread runs.
        (status(&shared).console).push_str(if mute { NEVER_DIALS } else { "" });
        status(&shared).freezing = freezing;
        status(&shared).set_ups.clone_from(&self.set_ups);
        let (ours, model) = (Arc::clone(&shared), create.model);
        let thread = thread::Builder::new()
            .name("sim-sandboxd".to_owned())
            .spawn(move || sandboxd(meets, mute, hung, &hello, model, &ours))
            .map_err(|error| format!("the sandbox's thread didn't start: {error}"))?;
        ended(&thread, mute && !hung);
        let late = made == Made::Slow && by.slept();
        let mut state = self.state();
        let id = format!("sim-{}", state.next);
        state.next += 1;
        let given = given.into_iter().map(|given| format!("{id} holds {given}"));
        state.companions.extend(given);
        state.modes.extend(mode);
        state.models.push(model);
        state.classes.push(create.class.clone());
        (state.hard_ends).push((create.name.to_string(), create.hard_end));
        let sandbox = Sandbox {
            run: create.run.clone(),
            name: create.name.to_string(),
            refusals,
            last,
            listing,
            shared,
            thread,
            companions,
        };
        state.sandboxes.insert(id.clone(), sandbox);
        if made == Made::Lost || late {
            let failed = if made == Made::Lost {
                "failed"
            } else {
                "gave up at its deadline"
            };
            return Err(format!(
                "the simulated create {failed}, and can't name what it made: expected the run's \
                 list to find it"
            ));
        }
        Ok(SandboxId::from(id))
    }

    // What makes the status that each container of the new sandbox `name` shares with its thread,
    // by the container's name. Only a sandbox that holds companions, an `accompanied` one, meets
    // in turns.
    fn fresh(&self, name: &str, accompanied: bool) -> impl Fn(&str) -> Arc<Mutex<Status>> {
        let state = self.state();
        let (record, time) = (state.record.clone(), state.time.clone());
        drop(state);
        let turn = turns_of(self.turns.filter(|_| accompanied));
        let brief = (self.brief).and_then(|(sandbox, brief)| (sandbox == name).then_some(brief));
        let ends_main = self.ends_main;
        move |container| {
            let mut status = Status::new(record.clone(), time.clone());
            status.turn = turn(container);
            status.ends = status.turn.as_ref().map(|turn| Arc::clone(&turn.turns));
            status.brief = brief == Some(container);
            if ends_main == Some(container) {
                status.stalled = true;
                status.stall_to = Some(Duration::from_secs(1));
            }
            Arc::new(Mutex::new(status))
        }
    }

    // Starts each of `beside`, a companion with where it listens. Returns what each was given,
    // and what the sandbox keeps of each.
    fn accompanied(
        &self,
        beside: Vec<(TcpListener, CompanionDial)>,
        hello: &Value,
        fresh: &impl Fn(&str) -> Arc<Mutex<Status>>,
    ) -> Result<(Vec<String>, Vec<Beside>), String> {
        let (mut given, mut companions) = (Vec::new(), Vec::new());
        for (listener, dial) in beside {
            let shared = fresh(dial.name.as_str());
            let (shown, thread) = self.beside(listener, dial, hello, &shared)?;
            given.push(shown);
            companions.push((shared, thread));
        }
        Ok((given, companions))
    }

    // Starts the companion that `dial` describes, which listens at `listener`, on a thread of its
    // own, which shares `shared` with it. Returns what it was given, as a test shows it, and the
    // thread.
    fn beside(
        &self,
        listener: TcpListener,
        dial: CompanionDial,
        hello: &Value,
        shared: &Arc<Mutex<Status>>,
    ) -> Result<(String, JoinHandle<()>), String> {
        let CompanionDial {
            name,
            image,
            user,
            relayed: Relayed { grant, identity },
        } = dial;
        let image = self.own("a companion's image", image.as_str())?;
        let Some(image) = image.strip_prefix(COMPANION) else {
            return Err(format!(
                "`{image}` wasn't published as a companion's image: publish it as one"
            ));
        };
        let who = format!("{}:{}", user.uid, user.gid);
        let given = format!("`{name}`, of image {image}, as {who}");
        let server = if self.impostor == Some(name.as_str()) {
            Secured::Impostor(edge::other_server())
        } else {
            Secured::Companion(relayed::server(&identity))
        };
        let (ours, hello) = (Arc::clone(shared), hello.clone());
        let thread = thread::Builder::new()
            .name(format!("sim-{name}"))
            .spawn(move || listen(listener, &server, &grant, &hello, false, &ours))
            .map_err(|error| format!("a companion's thread didn't start: {error}"))?;
        Ok((given, thread))
    }

    // When `create` gives up, by the run's clock on a simulated host.
    fn by(&self, create: &Create) -> By {
        let unix = create.by.since_epoch();
        match &self.state().time {
            Some(time) => By::Run(time.clone(), time.of_unix(unix)),
            None => By::Machine(Deadline::at_unix(unix)),
        }
    }

    fn console_of(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        let state = self.state();
        let ours = state.sandboxes.get(id.as_str());
        let Some(sandbox) = ours.filter(|sandbox| sandbox.of(run)) else {
            return Err(format!(
                "{} is no sandbox of run {}: name one that the run's list finds",
                id.as_str(),
                run.as_str()
            ));
        };
        let text = status(&sandbox.shared).console.clone();
        Ok(Console { text })
    }
}

// A create's deadline: by the run's clock on a simulated host, as a time since the run started,
// and else by the machine's.
enum By {
    Run(SimTime, Duration),
    Machine(Deadline),
}

impl By {
    fn passed(&self) -> bool {
        match self {
            Self::Run(time, at) => time.now() >= *at,
            Self::Machine(by) => by.remaining().is_none(),
        }
    }

    // Waits as a `SLOW` create does, and returns whether it gave up at the deadline.
    fn slept(&self) -> bool {
        match self {
            Self::Run(time, at) => time.wait_until(*at),
            Self::Machine(by) => thread::sleep(SLOW_CREATE.min(by.remaining().unwrap_or_default())),
        }
        self.passed()
    }
}

/// An image whose digest is `name`'s bytes, which the provider reads as a sentinel.
pub(crate) fn image(name: &str) -> Image {
    let mut bytes = [0; 32];
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    Image::try_from(String::from(Sha256Digest::from(bytes))).unwrap()
}

impl Subject for Sim {
    fn connect(&self) -> Result<Box<dyn Provider + '_>, String> {
        Ok(Box::new(Self {
            platform: self.platform,
            ready: Ready {
                report: self.ready.report.clone(),
                classes: self.ready.classes.clone(),
            },
            state: Arc::clone(&self.state),
            set_ups: self.set_ups.clone(),
            once_logged: self.once_logged.clone(),
            step: self.step,
            listens: self.listens,
            brief: self.brief,
            turns: self.turns,
            impostor: self.impostor,
            ends_main: self.ends_main,
            publishes_assets: self.publishes_assets,
            unheld: self.unheld,
        }))
    }

    fn locals(&self, _: &Path) -> Locals {
        Locals {
            image: image("sim"),
            sandboxd: PathBuf::from("/sim/sandboxd"),
            mute: PathBuf::from(MUTE),
            broken: PathBuf::from(LOST),
            unreachable_image: image(UNPUBLISHED),
            unreachable_sandboxd: PathBuf::from(UNPUBLISHED),
        }
    }

    fn stall(&self, id: &SandboxId) {
        let state = self.state();
        status(&state.sandboxes[id.as_str()].shared).stalled = true;
    }

    fn held(&self, run: &RunTag) -> Vec<SandboxId> {
        let state = self.state();
        // An ended sandbox that its list leaves out stands for one the platform has freed, though
        // the provider keeps it until it is deleted, to end its thread.
        let freed = |sandbox: &Sandbox| {
            matches!(sandbox.listing, Listing::LeftOutOnceEnded) && sandbox.ended()
        };
        let held = (state.sandboxes.iter())
            .filter(|(_, sandbox)| sandbox.of(run) && !freed(sandbox))
            .map(|(id, _)| id);
        // A deleted sandbox whose thread still runs stands for one still ending.
        let ending = (state.deleted.iter())
            .filter(|deleted| deleted.run.as_str() == run.as_str())
            .filter(|deleted| deleted.shared.strong_count() > 0)
            .map(|deleted| &deleted.id);
        held.chain(ending)
            .map(|id| SandboxId::from(id.clone()))
            .collect()
    }

    // Its creates refuse a role its run holds no simulated CPUs for.
    fn reserves(&self) -> bool {
        true
    }
}

fn status(shared: &Mutex<Status>) -> MutexGuard<'_, Status> {
    stdx::unpoisoned(shared.lock())
}

struct Faults {
    made: Made,
    dialing: Dialing,
    listing: Listing,
    refusals: u32,
    last: bool,
    freezing: Freezing,
}

#[derive(PartialEq, Eq)]
enum Made {
    Named,
    Lost,
    Slow,
}

#[derive(PartialEq, Eq)]
enum Dialing {
    Hello,
    Mute,
    Hung,
}

impl Dialing {
    fn silent(&self) -> (bool, bool) {
        match self {
            Self::Hello => (false, false),
            Self::Mute => (true, false),
            Self::Hung => (true, true),
        }
    }
}

impl Faults {
    fn of(names: impl Fn(&str) -> bool) -> Self {
        let (lost, unlistable, vanishing) = (
            names(LOST) || names(LOST_REFUSED),
            names(UNLISTABLE),
            names(VANISHING),
        );
        let listing = if unlistable {
            Listing::Failing
        } else if vanishing {
            Listing::LeftOutOnceEnded
        } else {
            Listing::Shown
        };
        let made = if lost {
            Made::Lost
        } else if names(SLOW) {
            Made::Slow
        } else {
            Made::Named
        };
        let dialing = if unlistable || names(HUNG) || names(HUNG_LAST) || names(HUNG_REFUSED) {
            Dialing::Hung
        } else if lost || vanishing || names(MUTE) {
            Dialing::Mute
        } else {
            Dialing::Hello
        };
        let refusals = if names(UNDELETABLE) || names(UNDELETABLE_LAST) {
            u32::MAX
        } else {
            u32::from(names(REFUSED_ONCE) || names(HUNG_REFUSED) || names(LOST_REFUSED))
        };
        Self {
            made,
            dialing,
            listing,
            refusals,
            last: names(LAST) || names(HUNG_LAST) || names(UNDELETABLE_LAST),
            freezing: if names(SCRIBBLED) {
                Freezing::Scribbler
            } else if names(UNFREEZABLE) {
                Freezing::Unkillable
            } else {
                Freezing::Killed
            },
        }
    }
}

fn stop(sandbox: Sandbox) {
    let Sandbox {
        run: _,
        name: _,
        refusals: _,
        last: _,
        listing: _,
        shared,
        thread,
        companions,
    } = sandbox;
    // Its companions end with it.
    for (shared, thread) in iter::once((shared, thread)).chain(companions) {
        let mut status = status(&shared);
        status.deleted = true;
        if let Some(connection) = status.connection.take() {
            let _ = connection.shutdown(Shutdown::Both);
        }
        drop(status);
        // A thread that hangs waits to be woken once its sandbox is deleted.
        thread.thread().unpark();
        // Only a bug panics the thread, and joining raises its panic here.
        thread.join().unwrap();
    }
}

// Waits for the thread of a sandbox that `ends` at once to end, so that every list after its
// create finds it ended.
fn ended(thread: &JoinHandle<()>, ends: bool) {
    while ends && !thread.is_finished() {
        thread::sleep(AWAIT_POLL);
    }
}

const NEVER_DIALS: &str = "sandboxd: a simulated one, which never dials\n";

// How a sandbox meets the gateway: by dialing its socket, or by listening for a peer that
// presents its grant.
enum Meets {
    Dials(PathBuf),
    Listens(TcpListener, RegistrationGrant),
}

impl Meets {
    // The mode of the directory of the sockets, if it dials one.
    fn mode(&self) -> Option<u32> {
        let Self::Dials(socket) = self else {
            return None;
        };
        let sockets = fs::metadata(socket.parent().unwrap().parent().unwrap()).unwrap();
        Some(sockets.permissions().mode() & 0o777)
    }
}

// A container's connection to the gateway. It is its socket, a connection from the edge, or a
// companion's end of its own TLS.
enum Wire {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(tls::Stream),
}

impl Wire {
    // It and its clone, which a delete shuts down.
    fn cloned(self) -> io::Result<(Self, Self)> {
        let other = match &self {
            Self::Unix(stream) => Self::Unix(stream.try_clone()?),
            Self::Tcp(stream) => Self::Tcp(stream.try_clone()?),
            Self::Tls(stream) => Self::Tls(stream.try_clone()?),
        };
        Ok((self, other))
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match (self, how) {
            (Self::Unix(stream), how) => stream.shutdown(how),
            (Self::Tcp(stream), how) => stream.shutdown(how),
            (Self::Tls(stream), Shutdown::Both) => stream.shutdown(),
            // Only an op that goes out as its session ends stops the reads alone.
            (Self::Tls(_), Shutdown::Read | Shutdown::Write) => panic!(
                "a companion's connection ends both ways at once, under TLS: script no op in a \
                 companion, whose session is passive"
            ),
        }
    }
}

impl io::Read for Wire {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(buffer),
            Self::Tcp(stream) => stream.read(buffer),
            Self::Tls(stream) => (&*stream).read(buffer),
        }
    }
}

impl io::Write for Wire {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(buffer),
            Self::Tcp(stream) => stream.write(buffer),
            Self::Tls(stream) => (&*stream).write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
            Self::Tls(stream) => (&*stream).flush(),
        }
    }
}

// What secures a connection that a container takes.
enum Secured {
    // The provider's edge, before the connection reaches `main`.
    Edge,
    // The companion's own TLS, with the identity that it was given.
    Companion(tls::Server),
    // TLS with an identity that the gateway didn't issue.
    Impostor(tls::Server),
}

/// The turn at which a sandbox's provider lists it as ended, though its sessions go on. No
/// container takes it, so it is the last.
pub(crate) const ENDS: &str = "the sandbox ends";

// The turns in which a sandbox's containers meet the gateway (`Sim::meeting_in_turn`).
struct Turns {
    // Each turn's container, and the seconds that the clock reads as it says its hello.
    turns: &'static [(&'static str, u64)],
    ended_count: Mutex<usize>,
}

// Each container's turn among `turns`, by the container's name, if its sandbox meets in turns.
fn turns_of(turns: Option<&'static [(&'static str, u64)]>) -> impl Fn(&str) -> Option<Turn> {
    let turns = turns.map(|turns| {
        Arc::new(Turns {
            turns,
            ended_count: Mutex::new(0),
        })
    });
    move |container| {
        let turns = Arc::clone(turns.as_ref()?);
        let index = turns.turns.iter().position(|(turn, _)| *turn == container);
        Some(Turn { turns, index })
    }
}

// A container's turn among its sandbox's.
#[derive(Clone)]
struct Turn {
    turns: Arc<Turns>,
    // None for a container without a turn, which never says hello.
    index: Option<usize>,
}

impl Turn {
    // Waits for the turn, and moves the clock to its time. Returns whether it came: a container
    // without a turn waits until its sandbox is deleted.
    fn came(&self, shared: &Mutex<Status>) -> bool {
        let waited = Deadline::after(TURN_WAITS);
        while self.index != Some(*stdx::unpoisoned(self.turns.ended_count.lock())) {
            if status(shared).deleted {
                return false;
            }
            assert!(
                self.index.is_none() || waited.remaining().is_some(),
                "a container waited {TURN_WAITS:?} for its turn to meet the gateway: expected \
                 the run to meet every container of its sandbox at once"
            );
            thread::sleep(AWAIT_POLL);
        }
        let seconds = self.index.map(|index| self.turns.turns[index].1);
        if let (Some(time), Some(seconds)) = (&status(shared).time, seconds) {
            time.reach(Duration::from_secs(seconds));
        }
        true
    }

    // Ends the turn, so that the next one comes. If that is `ENDS`, it moves `time` to its
    // seconds, once the sandbox is listed as ended.
    fn end(&self, time: Option<&SimTime>) {
        let mut ended_count = stdx::unpoisoned(self.turns.ended_count.lock());
        *ended_count += 1;
        if let (Some(time), Some((ENDS, seconds))) = (time, self.turns.turns.get(*ended_count)) {
            time.reach(Duration::from_secs(*seconds));
        }
    }
}

// Ends the turn of the container whose status is `shared`, if it still has one.
fn end_turn(shared: &Mutex<Status>) {
    let mut status = status(shared);
    if let Some(turn) = status.turn.take() {
        turn.end(status.time.as_ref());
    }
}

impl Turns {
    // Whether the turn `ENDS` has come.
    fn gone(&self) -> bool {
        let ended_count = *stdx::unpoisoned(self.ended_count.lock());
        (self.turns.get(ended_count)).is_some_and(|(turn, _)| *turn == ENDS)
    }
}

fn sandboxd(
    meets: Meets,
    mute: bool,
    hung: bool,
    hello: &Value,
    model: bool,
    shared: &Mutex<Status>,
) {
    if mute {
        // A sandbox that never dials doesn't listen either.
        drop(meets);
        // A park can end spuriously, so the deletion is checked again.
        while hung && !status(shared).deleted {
            thread::park();
        }
    } else {
        match meets {
            Meets::Dials(socket) => dial(&socket, hello, model, shared),
            Meets::Listens(listener, grant) => {
                listen(listener, &Secured::Edge, &grant, hello, model, shared);
            }
        }
    }
    if status(shared).deleted {
        thread::sleep(ENDING);
    }
}

fn dial(socket: &Path, hello: &Value, model: bool, shared: &Mutex<Status>) {
    match UnixStream::connect(socket).and_then(|connection| Wire::Unix(connection).cloned()) {
        Ok(connection) => {
            if let Some(session) = opened(connection, hello, None, shared) {
                serve(session, model, shared);
            }
        }
        Err(error) => {
            let at = socket.display();
            let failed = format!("sandboxd: connecting to the gateway at {at} failed: {error}");
            status(shared).console.push_str(&failed);
        }
    }
}

// Takes connections one after another, so that a delete ends the wait, and serves the session of
// the first that it opens. Each is secured as `secured` says. Where the sandbox's containers meet
// in turns, it says its hello at its turn, and an impostor shows its certificate at its.
fn listen(
    listener: TcpListener,
    secured: &Secured,
    grant: &RegistrationGrant,
    hello: &Value,
    model: bool,
    shared: &Mutex<Status>,
) {
    let turn = status(shared).turn.clone();
    let came = || turn.as_ref().is_none_or(|turn| turn.came(shared));
    listener.set_nonblocking(true).unwrap();
    while !status(shared).deleted {
        let taken = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(AWAIT_POLL);
                continue;
            }
            Err(error) => {
                let failed = format!("sandboxd: taking a connection failed: {error}");
                status(shared).console.push_str(&failed);
                return;
            }
        };
        taken.set_nonblocking(false).unwrap();
        let handshake = Deadline::after(test_support::HUNG);
        let wire = match secured {
            Secured::Edge => Wire::Tcp(taken),
            Secured::Companion(server) => match server.accept(taken, handshake) {
                Ok(stream) => Wire::Tls(stream),
                // A connection that is no TLS client's, or that ended, leaves the next one.
                Err(_) => continue,
            },
            Secured::Impostor(server) => {
                if came() {
                    // The gateway refuses the certificate, which fails the handshake.
                    drop(server.accept(taken, handshake));
                    end_turn(shared);
                }
                return;
            }
        };
        if !came() {
            return;
        }
        if let Some(session) = opened(wire.cloned().unwrap(), hello, Some(grant), shared) {
            // No other peer reaches the session's container.
            drop(listener);
            serve(session, model, shared);
            return;
        }
    }
}

// The session on `connection`, if it opens with a peer that presents `grant`, where there is one
// to present. The clone is kept for a delete to shut down.
fn opened(
    (mut connection, other): (Wire, Wire),
    hello: &Value,
    grant: Option<&RegistrationGrant>,
    shared: &Mutex<Status>,
) -> Option<Wire> {
    let mut kept = status(shared);
    // A sandbox deleted as it met the gateway has no session to serve.
    if kept.deleted {
        return None;
    }
    kept.connection = Some(other);
    drop(kept);
    // Unlike `sandboxd`, it prints no refusal: a run reads the console of a start that failed as
    // soon as the refusal is sent, so what it found would depend on a race. A connection may also
    // end before the session opens, as a delete ends it.
    let accepted = grant.is_none_or(|grant| claimed(&mut connection, grant)) && {
        let sent = frame::write(&mut connection, hello, &[]);
        let answer = sent.and_then(|()| frame::read::<HelloReply>(&mut connection));
        matches!(answer, Ok(Some((HelloReply::Accepted, _))))
    };
    if !accepted {
        // Its clone too, so that the connection closes.
        status(shared).connection = None;
        return None;
    }
    Some(connection)
}

fn claimed(connection: &mut Wire, grant: &RegistrationGrant) -> bool {
    let ours = matches!(read_grant(connection), Ok(Some(presented)) if presented == *grant);
    ours && frame::write(connection, &Admission::Admitted, &[]).is_ok()
}

enum Step {
    /// An op, whose payload follows it, made again while it is refused as busy if `retried`.
    Op {
        call: OpCall,
        payload: Vec<u8>,
        retried: bool,
    },
    /// A `status` or a session's `status` made until its reply gives `state`.
    Await {
        call: OpCall,
        state: String,
        /// What the run log is then to hold before the next step.
        then: Option<String>,
    },
    /// A model request, whose response's part or end the next step waits for.
    Model {
        model: String,
        chat: bool,
        said: Vec<String>,
        fields: Map<String, Value>,
        wait: Wait,
    },
    /// A wait of that many seconds.
    Sleep(u64),
    /// The sandbox's stall, as the `stall` program's, with no step after it.
    Stall(Duration),
    /// The `<kind>` of `await_log <kind>`.
    Logged(String),
    File(String),
    /// The command's exit with 0.
    Exit,
    /// The answer to the collects of a `held` directory.
    Release,
    /// A result, `{"raw_score": …}`, of the last number read.
    Result,
    /// The session's end.
    End(End),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Crash,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wait {
    Part,
    End,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a fact of the fake command's own, which its steps set apart"
)]
struct Caller {
    stream: u32,
    steps: VecDeque<Step>,
    op: u32,
    awaiting: Option<(OpCall, String, Option<String>)>,
    /// The call made last, with its payload, until its reply other than a busy refusal comes.
    calling: Option<(OpCall, Vec<u8>)>,
    exited: bool,
    endpoint: bool,
    model: Option<u32>,
    open: bool,
    waits: Option<Wait>,
    stdout: String,
    read: String,
    result: Option<Vec<u8>>,
    end: Option<End>,
    released: bool,
    // Whether an `await_log` step waits for what the steps before it queued to go out.
    flushing: bool,
    // Where the sandbox's stall moves the clock to, once a `stall` step says so.
    stall: Option<Duration>,
    /// The run's record, if `Sim::records` named it.
    record: Option<PathBuf>,
    time: Option<SimTime>,
}

impl Caller {
    fn new(
        stream: u32,
        steps: VecDeque<Step>,
        endpoint: bool,
        (record, time): (Option<PathBuf>, Option<SimTime>),
    ) -> Self {
        Self {
            stream,
            steps,
            op: 0,
            awaiting: None,
            calling: None,
            exited: false,
            endpoint,
            model: None,
            open: false,
            waits: None,
            stdout: String::new(),
            read: String::new(),
            result: None,
            end: None,
            released: false,
            flushing: false,
            stall: None,
            record,
            time,
        }
    }

    fn answered(&mut self, reply: &OpReply, replies: &mut Vec<(FromSandbox, Vec<u8>)>) -> bool {
        if let OpReply::LeaseStatus(LeaseStatusReply {
            last: Some(Last::Command(command)),
            ..
        }) = reply
        {
            self.read.clone_from(&command.stdout);
        }
        if let Some((call, payload)) = self.calling.take()
            && matches!(reply, OpReply::Refused { busy: true, .. })
        {
            thread::sleep(AWAIT_POLL);
            self.make(call.clone(), payload.clone(), replies);
            self.calling = Some((call, payload));
            return false;
        }
        if let Some((call, state, then)) = self.awaiting.take() {
            if !reached(reply, &state) {
                thread::sleep(AWAIT_POLL);
                self.make(call.clone(), Vec::new(), replies);
                self.awaiting = Some((call, state, then));
                return false;
            }
            if let (Some(part), Some(record)) = (then, &self.record) {
                logged(record, &part);
            }
        }
        self.next(replies)
    }

    #[expect(clippy::too_many_lines, reason = "one arm per kind of step")]
    fn next(&mut self, replies: &mut Vec<(FromSandbox, Vec<u8>)>) -> bool {
        loop {
            let (call, payload) = match self.steps.pop_front() {
                Some(Step::Op {
                    call,
                    payload,
                    retried,
                }) => {
                    if retried {
                        self.calling = Some((call.clone(), payload.clone()));
                    }
                    (call, payload)
                }
                Some(Step::Model {
                    model,
                    chat,
                    said,
                    fields,
                    wait,
                }) => {
                    if self.request((&model, chat), &said, fields, replies) {
                        self.waits = Some(wait);
                        return false;
                    }
                    continue;
                }
                Some(Step::Await { call, state, then }) => {
                    self.awaiting = Some((call.clone(), state, then));
                    (call, Vec::new())
                }
                Some(Step::Sleep(seconds)) => {
                    // On a simulated host, as Kubernetes' fake `Sleep` steps its clock:
                    // https://github.com/kubernetes/utils/blob/ca04ba58ecab621c984998618739fbafa14398ad/clock/testing/fake_clock.go#L244-L247
                    let seconds = Duration::from_secs(seconds);
                    match &self.time {
                        Some(time) => time.reach(time.now() + seconds),
                        None => thread::sleep(seconds),
                    }
                    continue;
                }
                Some(Step::File(path)) => {
                    let record = self.record.as_ref().unwrap();
                    await_file(&record.join(path));
                    continue;
                }
                Some(Step::Logged(part)) if !replies.is_empty() => {
                    self.steps.push_front(Step::Logged(part));
                    self.flushing = true;
                    return false;
                }
                Some(Step::Logged(part)) => {
                    let record = self.record.as_ref().unwrap();
                    logged(record, &part);
                    continue;
                }
                Some(Step::Exit) => {
                    self.exit(0, replies);
                    continue;
                }
                Some(Step::Release) => {
                    self.released = true;
                    continue;
                }
                Some(Step::Stall(to)) => {
                    self.stall = Some(to);
                    return false;
                }
                Some(Step::Result) => {
                    let score: i64 = self.read.trim().parse().unwrap();
                    self.result = Some(json!({ "raw_score": score }).to_string().into_bytes());
                    continue;
                }
                Some(Step::End(end)) => {
                    self.end = Some(end);
                    return true;
                }
                None if self.open => {
                    self.waits = Some(Wait::End);
                    return false;
                }
                None => {
                    self.exit(0, replies);
                    return false;
                }
            };
            self.make(call, payload, replies);
            if let Some(&Step::End(end)) = self.steps.front() {
                self.end = Some(end);
            }
            return self.end.is_some();
        }
    }

    fn make(&mut self, call: OpCall, payload: Vec<u8>, replies: &mut Vec<(FromSandbox, Vec<u8>)>) {
        self.op += 1;
        let (op, size) = (self.op, u64::try_from(payload.len()).unwrap());
        replies.push((FromSandbox::Op { op, call, size }, Vec::new()));
        if size > 0 {
            replies.push((FromSandbox::OpData { op }, payload));
        }
    }

    fn request(
        &mut self,
        (model, chat): (&str, bool),
        said: &[String],
        fields: Map<String, Value>,
        replies: &mut Vec<(FromSandbox, Vec<u8>)>,
    ) -> bool {
        if !self.endpoint {
            self.print("model request: connection refused");
            self.steps.clear();
            self.exit(1, replies);
            return false;
        }
        let request = self.model.map_or(0, |request| request + 1);
        (self.model, self.open) = (Some(request), true);
        self.read.clear();
        // Each request repeats the conversation's first item, as a harness's requests do.
        let item = |text: &str| json!({ "type": "message", "role": "user", "content": text });
        let mut input = vec![item("You are a simulated agent."), item(&said[0])];
        input.extend(said[1..].iter().map(|part| {
            let content = json!([{ "type": "input_text", "text": part }]);
            json!({ "type": "message", "role": "user", "content": content })
        }));
        let mut body = fields;
        body.insert("model".to_owned(), json!(model));
        let (conversation, path) = if chat {
            ("messages", "/v1/chat/completions")
        } else {
            body.insert("store".to_owned(), json!(false));
            ("input", "/responses")
        };
        body.entry(conversation).or_insert(json!(input));
        let body = Value::Object(body).to_string();
        let (method, path) = ("POST".to_owned(), path.to_owned());
        let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let headers = vec![
            header("content-type", "application/json"),
            header("user-agent", "sim"),
        ];
        let size = u64::try_from(body.len()).unwrap();
        let head = FromSandbox::ModelRequest {
            request,
            method,
            path,
            headers,
            size,
        };
        replies.push((head, Vec::new()));
        replies.push((FromSandbox::ModelData { request }, body.into_bytes()));
        true
    }

    fn heard(
        &mut self,
        response: ToSandbox,
        body: &[u8],
        replies: &mut Vec<(FromSandbox, Vec<u8>)>,
    ) -> Option<bool> {
        let (request, part) = match response {
            ToSandbox::ModelResponse {
                request,
                status,
                headers,
            } => {
                self.print(&format!("model request {request}: {status} {headers:?} "));
                (request, None)
            }
            ToSandbox::ModelData { request } => {
                let text = String::from_utf8_lossy(body);
                self.read.push_str(&text);
                self.stdout.push_str(&text.replace('\n', "\\n"));
                (request, Some(Wait::Part))
            }
            ToSandbox::ModelEnd { request, .. } => (request, Some(Wait::End)),
            other => panic!("{other:?} is no frame of a model response"),
        };
        if self.model != Some(request) {
            return None;
        }
        self.open &= part != Some(Wait::End);
        if part.is_none() || self.waits != part {
            return Some(false);
        }
        self.waits = None;
        Some(self.next(replies))
    }

    // Each line ends as the next begins, so that what it printed of a response is the same
    // whether the response's end comes before its output is collected or after.
    fn print(&mut self, text: &str) {
        if !self.stdout.is_empty() {
            self.stdout.push('\n');
        }
        self.stdout.push_str(text);
    }

    fn exit(&mut self, code: i32, replies: &mut Vec<(FromSandbox, Vec<u8>)>) {
        if self.exited {
            return;
        }
        let (stream, status) = (self.stream, ExitStatus::Code(code));
        replies.push((FromSandbox::Exited { stream, status }, Vec::new()));
        self.exited = true;
    }
}

fn reached(reply: &OpReply, state: &str) -> bool {
    let Some(end) = state.strip_prefix("transfer ") else {
        return state_name(reply) == state;
    };
    let OpReply::LeaseStatus(LeaseStatusReply {
        last: Some(Last::Transfer(TransferStatus {
            end: Some(ended), ..
        })),
        ..
    }) = reply
    else {
        return false;
    };
    json!(ended).as_object().unwrap().contains_key(end)
}

fn state_name(reply: &OpReply) -> String {
    match reply {
        OpReply::Status(StatusReply { state, .. }) => match state {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Completed { .. } => "completed",
            JobState::Errored { .. } => "errored",
        }
        .to_owned(),
        OpReply::LeaseStatus(LeaseStatusReply { state, .. }) => {
            json!(state).as_str().unwrap().to_owned()
        }
        _ => String::new(),
    }
}

// A step is an op, `ops`, `status <job>` or `call <function> <payload> [<name>=<value>]...`, where
// a payload that is a number is that many bytes of `x`, and any other is its own bytes;
// `<session>.open [<seconds>]`, `<session>.run <lease> <seconds>|- <argv>...`, without a timeout
// for `-`, `<session>.status <lease>` or `<session>.close <lease>`; `<session>.put <lease> <tree>
// <to> [replace]` or `<session>.get <lease> <from> <to>`. An op is made once the one before it is
// answered. A call refused as busy is made again, as `sandboxctl call --wait` makes it;
// `try_call`, alike, takes that refusal as its answer, as `sandboxctl call` does.
//
// `await <job> <state>` makes `status <job>` until its reply's state is `state`, then waits until
// the run log holds the job's teardown, if `Sim::records` named the record, so that the log orders
// what the agent does next after the call's end; `await_result <job> <state>` doesn't wait for the
// teardown. `await_lease <session> <lease> <state>` makes `<session>.status <lease>` until its
// reply's state is `state`; `await_transfer <session> <lease> moved|failed` until its last transfer
// ended so. `await_log <kind>` waits until the run log holds an entry of kind `kind`, in the record
// that `Sim::records` named. An optional caller limits that wait to the named caller's event.
// It waits once what the steps before it sent has gone out, as a process's writes would.
//
// `model <model> <text> [<part>...]` is a model request that names `model`, with `text` as its
// input, then each `part`, and the next step waits for its response's end; the body holds too the
// fields of each part that is a JSON object, in place of an input, or of the conversation if they
// hold its field. `chat` is alike through Chat Completions; `ask <model> <text>` is one whose
// response's first part the next step waits for.
//
// `result` writes a result, `{"raw_score": …}`, of what a lease's command printed, or a model
// answered; `sleep <seconds>`; `exit` exits the command with 0, and the steps after it still play,
// as a process the command left would; `release` lets a collect of a directory named `held` go, and
// any later one. `crash` and `close` end the session: after an op, `crash` reads nothing more as
// the op goes out, so that its reply, which can't be written, ends the session, and `close` closes
// the connection, so that the end reaches the gateway behind the op.
#[expect(clippy::too_many_lines, reason = "one arm per kind of step")]
fn step(arg: &str) -> Step {
    let words: Vec<&str> = arg.split(' ').collect();
    let grant = || Name::try_from(words[1].to_owned()).unwrap();
    let payload = || match words[2].parse() {
        Ok(size) => vec![b'x'; size],
        Err(_) if words[2] == "binary" => vec![0, 255, 1],
        Err(_) => words[2].as_bytes().to_vec(),
    };
    let (call, payload) = match words[..] {
        ["ops"] => (OpCall::Ops, Vec::new()),
        ["status", job] => {
            let job = job.parse().unwrap();
            (OpCall::Status { job }, Vec::new())
        }
        [kind @ ("call" | "try_call"), _, _, ref given @ ..] => {
            let arguments = arguments(given);
            let call = OpCall::Call {
                grant: grant(),
                arguments,
            };
            if kind == "try_call" {
                return Step::Op {
                    call,
                    payload: payload(),
                    retried: false,
                };
            }
            (call, payload())
        }
        [kind @ ("await" | "await_result"), job, state] => {
            let job: u64 = job.parse().unwrap();
            let then =
                (kind == "await").then(|| format!(r#"{{"job":{job},"kind":"call_torn_down"}}"#));
            let (call, state) = (OpCall::Status { job }, state.to_owned());
            return Step::Await { call, state, then };
        }
        [function, ..] if function.contains('.') => (session_call(&words), Vec::new()),
        ["await_lease", grant, lease, state] => {
            let call = lease_status(grant, lease);
            return Step::Await {
                call,
                state: (*state).to_owned(),
                then: None,
            };
        }
        ["await_transfer", grant, lease, end] => {
            let call = lease_status(grant, lease);
            let state = format!("transfer {end}");
            return Step::Await {
                call,
                state,
                then: None,
            };
        }
        [kind @ ("model" | "chat" | "ask"), model, _, ..] => {
            return model_step(kind, model, &words[2..]);
        }
        ["sleep", seconds] => return Step::Sleep(seconds.parse().unwrap()),
        ["await_file", path] => return Step::File((*path).to_owned()),
        ["await_log", kind] => return Step::Logged(format!(r#""kind":"{kind}""#)),
        ["await_log", kind, field] if field.contains('=') => {
            let (name, value) = field.split_once('=').unwrap();
            return Step::Logged(format!(r#""kind":"{kind}","{name}":{value}"#));
        }
        ["await_log", kind, caller] => {
            return Step::Logged(format!(r#""caller":"{caller}","kind":"{kind}""#));
        }
        ["exit"] => return Step::Exit,
        ["stall"] => return Step::Stall(Duration::ZERO),
        ["stall", seconds] => return Step::Stall(Duration::from_secs(seconds.parse().unwrap())),
        ["release"] => return Step::Release,
        ["result"] => return Step::Result,
        ["crash"] => return Step::End(End::Crash),
        ["close"] => return Step::End(End::Close),
        _ => panic!("`{arg}` is no step of the simulated sandboxd's"),
    };
    let retried = matches!(call, OpCall::Call { .. });
    Step::Op {
        call,
        payload,
        retried,
    }
}

// The caller's arguments that `given` writes, each `<name>=<value>`.
fn arguments(given: &[&str]) -> BTreeMap<Name, String> {
    (given.iter())
        .map(|text| {
            let (name, value) = text.split_once('=').unwrap();
            (Name::try_from(name.to_owned()).unwrap(), value.to_owned())
        })
        .collect()
}

fn model_step(kind: &str, model: &str, words: &[&str]) -> Step {
    let (fields, said): (Vec<&str>, Vec<&str>) =
        (words.iter()).partition(|word| word.starts_with('{'));
    let fields = (fields.into_iter())
        .flat_map(|fields| serde_json::from_str::<Map<String, Value>>(fields).unwrap())
        .collect();
    let wait = if kind == "ask" { Wait::Part } else { Wait::End };
    Step::Model {
        model: model.to_owned(),
        chat: kind == "chat",
        said: said.into_iter().map(str::to_owned).collect(),
        fields,
        wait,
    }
}

fn await_file(path: &Path) {
    let by = Deadline::after(LAST_WAITS);
    while !path.exists() {
        assert!(
            by.remaining().is_some(),
            "no recorded file {}",
            path.display()
        );
        thread::sleep(AWAIT_POLL);
    }
}

/// Waits, for a minute at most, until the run log in `record` holds `part` of a line.
pub(crate) fn logged(record: &Path, part: &str) {
    for _ in 0..6000 {
        let log = fs::read_to_string(record.join("log.jsonl")).unwrap_or_default();
        if log.contains(part) {
            return;
        }
        thread::sleep(AWAIT_POLL);
    }
    panic!("the run log held no `{part}` in a minute");
}

fn lease_status(grant: &str, lease: &str) -> OpCall {
    OpCall::Session {
        grant: Name::try_from(grant.to_owned()).unwrap(),
        op: SessionOp::Status {
            lease: lease.parse().unwrap(),
        },
    }
}

/// A session's op, as a step's `words` give it. A command or a copy in a container other than
/// `main` names its lease as `<lease>:<container>`.
fn session_call(words: &[&str]) -> OpCall {
    let (grant, op) = words[0].split_once('.').unwrap();
    let named = words.get(1).copied().unwrap_or_default();
    let (lease, container) = named.split_once(':').unwrap_or((named, "main"));
    let lease = || lease.parse().unwrap();
    let container = || Container::try_from(container.to_owned()).unwrap();
    let op = match (op, &words[1..]) {
        ("open", seconds) => SessionOp::Open {
            instance_seconds: seconds.first().map(|seconds| seconds.parse().unwrap()),
        },
        ("run", [_, timeout, command @ ..]) => {
            let command = command
                .iter()
                .map(|&arg| arg.to_owned())
                .collect::<Vec<_>>();
            SessionOp::Run {
                lease: lease(),
                container: container(),
                argv: Argv::try_from(command).unwrap(),
                timeout_seconds: timeout.parse().ok(),
            }
        }
        ("put", [_, tree, to, replace @ ..]) => SessionOp::Put {
            lease: lease(),
            container: container(),
            tree: AbsolutePath::try_from((*tree).to_owned()).unwrap(),
            to: AbsolutePath::try_from((*to).to_owned()).unwrap(),
            replace: replace == ["replace"],
        },
        ("get", [_, from, to]) => SessionOp::Get {
            lease: lease(),
            container: container(),
            from: AbsolutePath::try_from((*from).to_owned()).unwrap(),
            to: AbsolutePath::try_from((*to).to_owned()).unwrap(),
        },
        ("status", [_]) => SessionOp::Status { lease: lease() },
        ("close", [_]) => SessionOp::Close { lease: lease() },
        _ => panic!(
            "`{}` is no session op of the simulated sandboxd's",
            words.join(" ")
        ),
    };
    OpCall::Session {
        grant: Name::try_from(grant.to_owned()).unwrap(),
        op,
    }
}

#[derive(Default)]
struct Files {
    by_path: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    modes: BTreeMap<String, Mode>,
    dir: Option<AbsolutePath>,
    file: Option<String>,
}

impl Files {
    fn begin(
        &mut self,
        stream: u32,
        dir: AbsolutePath,
        root: Root,
        replies: &mut Vec<(FromSandbox, Vec<u8>)>,
    ) {
        let below = format!("{dir}/");
        let inside = |path: &String| *path == dir.as_str() || path.starts_with(&below);
        if root == Root::Replaced {
            self.dirs.retain(|path| !inside(path));
            self.by_path.retain(|path, _| !inside(path));
            self.modes.retain(|path, _| !inside(path));
        }
        let held = self.dirs.contains(dir.as_str())
            || (self.dirs.iter().chain(self.by_path.keys())).any(|path| path.starts_with(&below));
        let new = root != Root::Kept;
        if new && held {
            let message = format!("{dir}: File exists (os error 17)");
            replies.push((FromSandbox::Failed { stream, message }, Vec::new()));
            self.dir = None;
            return;
        }
        if new {
            self.dirs.insert(dir.to_string());
        }
        self.dir = Some(dir);
    }

    fn entry(&mut self, entry: Entry) {
        let Some(dir) = &self.dir else {
            return;
        };
        match entry {
            Entry::Dir { path, mode } => {
                let path = dir.join(&path).to_string();
                self.dirs.insert(path.clone());
                self.modes.insert(path, mode);
            }
            Entry::File { path, mode, .. } => {
                let path = dir.join(&path).to_string();
                self.modes.insert(path.clone(), mode);
                self.by_path.insert(path.clone(), Vec::new());
                self.file = Some(path);
            }
        }
    }

    fn data(&mut self, body: &[u8]) {
        if self.dir.is_none() {
            return;
        }
        let file = (self.file.as_ref()).and_then(|file| self.by_path.get_mut(file));
        file.unwrap().extend_from_slice(body);
    }

    fn end(&mut self, stream: u32, replies: &mut Vec<(FromSandbox, Vec<u8>)>) {
        if self.dir.take().is_some() {
            replies.push((FromSandbox::Done { stream }, Vec::new()));
        }
    }

    fn mode(&self, path: &str, made: Mode) -> Mode {
        self.modes.get(path).copied().unwrap_or(made)
    }

    fn below<'f>(&'f self, dir: &str) -> impl Iterator<Item = (&'f str, &'f [u8])> {
        let inside = format!("{dir}/");
        let files = self.by_path.iter();
        files.filter_map(move |(path, bytes)| Some((path.strip_prefix(&inside)?, &bytes[..])))
    }
}

fn exited(stream: u32, code: i32) -> (FromSandbox, Vec<u8>) {
    let status = ExitStatus::Code(code);
    (FromSandbox::Exited { stream, status }, Vec::new())
}

fn judge(
    payload: Option<&Vec<u8>>,
    stream: u32,
    replies: &mut Vec<(FromSandbox, Vec<u8>)>,
) -> Option<Vec<u8>> {
    match payload.map(Vec::as_slice) {
        Some(b"slow") => None,
        Some(payload) => {
            replies.push(exited(stream, 0));
            let result = json!({ "raw_score": payload.len() });
            let mut result = result.to_string().into_bytes();
            if payload == b"large" {
                result.resize(usize::try_from(RESULT_MAX_BYTES).unwrap() + 1, b' ');
            }
            Some(result)
        }
        None => {
            replies.push(exited(stream, 1));
            None
        }
    }
}

/// Where the sim's `judge` writes its result, which the tests' bodies get.
const RESULT: &str = "/pumpkin/out/result.json";

fn collect(
    stream: u32,
    dir: &AbsolutePath,
    served: &mut Served,
    replies: &mut Vec<(FromSandbox, Vec<u8>)>,
) {
    // A collect of a directory named `held` waits for the `release` step.
    if dir.as_str().ends_with("/held") && !served.caller.as_ref().is_some_and(|c| c.released) {
        served.held = Some((stream, dir.clone()));
        return;
    }
    // A collect of a file sends the tree of that one file, by its name, as `sandboxd`'s does.
    let printed = served.printed.get(dir.as_str()).map(String::as_bytes);
    let caller = served.caller.as_ref();
    let written = caller.and_then(|caller| caller.result.as_deref());
    let result = (dir.as_str() == RESULT)
        .then(|| served.result.as_deref().or(written))
        .flatten();
    let put = served.files.by_path.get(dir.as_str()).map(Vec::as_slice);
    if let Some(body) = put.or(printed).or(result) {
        let (_, name) = dir.as_str().rsplit_once('/').unwrap();
        send_file(
            stream,
            name,
            served.files.mode(dir.as_str(), file_mode()),
            body,
            replies,
        );
        replies.push((FromSandbox::End { stream }, Vec::new()));
        return;
    }
    let inside = format!("{dir}/");
    for full in &served.files.dirs {
        if let Some(path) = full.strip_prefix(&inside) {
            let path = RelativePath::try_from(path.to_owned()).unwrap();
            let mode = served.files.mode(full, dir_mode());
            let entry = Entry::Dir { path, mode };
            replies.push((FromSandbox::Entry { stream, entry }, Vec::new()));
        }
    }
    let served = &*served;
    let put = served
        .files
        .below(dir.as_str())
        .any(|(path, _)| path == COLLECTED);
    let mut tree = Vec::new();
    if !put {
        tree.push((COLLECTED, COLLECTED.as_bytes()));
    }
    if *dir == pumpkin_dir().join(&out_dir()) {
        let caller = served.caller.as_ref();
        let written = caller.and_then(|caller| caller.result.as_deref());
        let result = served.result.as_deref().or(written);
        tree.extend(result.map(|result| ("result.json", result)));
    }
    let stdout = served.caller.as_ref().map_or("", |caller| &caller.stdout);
    if *dir == pumpkin_dir().join(&log_dir()) && !stdout.is_empty() {
        tree.push(("command.stdout", stdout.as_bytes()));
    }
    let printed = (served.printed.iter()).filter_map(|(path, text)| {
        let name = path.strip_prefix(dir.as_str())?.strip_prefix('/')?;
        (!name.contains('/')).then_some((name, text.as_bytes()))
    });
    tree.extend(printed);
    tree.extend(served.files.below(dir.as_str()));
    for (path, body) in tree {
        let mode = served.files.mode(&format!("{dir}/{path}"), file_mode());
        send_file(stream, path, mode, body, replies);
    }
    replies.push((FromSandbox::End { stream }, Vec::new()));
}

fn send_file(
    stream: u32,
    path: &str,
    mode: Mode,
    body: &[u8],
    replies: &mut Vec<(FromSandbox, Vec<u8>)>,
) {
    let path = RelativePath::try_from(path.to_owned()).unwrap();
    let size = u64::try_from(body.len()).unwrap();
    let entry = Entry::File { path, size, mode };
    replies.push((FromSandbox::Entry { stream, entry }, Vec::new()));
    for data in body.chunks(frame::MAX_BODY_BYTES) {
        replies.push((FromSandbox::Data { stream }, data.to_vec()));
    }
}

#[derive(Default)]
struct Served {
    pending_start: Option<u32>,
    caller: Option<Caller>,
    files: Files,
    result: Option<Vec<u8>>,
    printed: BTreeMap<String, String>,
    running: BTreeSet<u32>,
    held: Option<(u32, AbsolutePath)>,
    // The held set-ups, which the sandbox's first put passes as it ends.
    set_up: Option<Arc<SetUps>>,
}

impl Served {
    // Ends a put, which the held set-ups hold once it has come whole, and then leave unanswered,
    // as the sandbox stalls. Returns whether the session ends once the put is answered.
    fn end(
        &mut self,
        stream: u32,
        replies: &mut Vec<(FromSandbox, Vec<u8>)>,
        shared: &Mutex<Status>,
    ) -> bool {
        if self.set_up.take().is_some_and(|set_ups| set_ups.pass()) {
            status(shared).stalled = true;
            return false;
        }
        self.files.end(stream, replies);
        std::mem::take(&mut status(shared).brief)
    }

    #[expect(clippy::too_many_lines, reason = "one arm per program")]
    fn start(
        &mut self,
        stream: u32,
        launch: &Launch,
        model: bool,
        replies: &mut Vec<(FromSandbox, Vec<u8>)>,
        shared: &Mutex<Status>,
    ) -> bool {
        match launch.argv.program() {
            "exit" | "exit-close" => {
                let code = launch.argv.args()[0].parse().unwrap();
                replies.push(exited(stream, code));
                return launch.argv.program() == "exit-close";
            }
            "stall" => stall(launch, shared),
            "crash" => return true,
            "where" => {
                let text = format!("{} {}", launch.cwd, json!(launch.env));
                self.printed.insert(launch.stdout.to_string(), text);
                replies.push(exited(stream, 0));
            }
            "mark" => {
                fs::write(status(shared).record.as_ref().unwrap().join("launched"), "").unwrap();
            }
            "ops" | "ops_before_started" => {
                let steps = launch.argv.args().iter().map(|arg| step(arg)).collect();
                let status = status(shared);
                let (record, time) = (status.record.clone(), status.time.clone());
                drop(status);
                let made = (self.caller).insert(Caller::new(stream, steps, model, (record, time)));
                return made.next(replies);
            }
            "worker" => self.worker(launch, stream, replies),
            "judge" => {
                let args = launch.argv.args();
                let payload = self.files.by_path.get(&args[0]);
                self.result = judge(payload, stream, replies);
                if let (Some(file), Some(result)) = (args.get(1), &self.result) {
                    self.files.by_path.insert(file.clone(), result.clone());
                }
            }
            "list" => {
                let dir = &launch.argv.args()[0];
                let inside = format!("{dir}/");
                // By path, each directory's ending in `/`.
                let mut lines = BTreeMap::new();
                for full in &self.files.dirs {
                    if let Some(path) = full.strip_prefix(&inside) {
                        let mode = self.files.mode(full, dir_mode());
                        lines.insert(format!("{path}/"), format!("{mode} {path}/"));
                    }
                }
                for (path, bytes) in self.files.below(dir) {
                    let mode = self.files.mode(&format!("{inside}{path}"), file_mode());
                    let text = String::from_utf8_lossy(bytes);
                    lines.insert(path.to_owned(), format!("{mode} {path}: {text}"));
                }
                let text = (lines.into_values()).collect::<Vec<_>>().join("\n");
                self.printed.insert(launch.stdout.to_string(), text);
                replies.push(exited(stream, 0));
            }
            "bytes" => {
                let bytes = self.files.by_path.get(&launch.argv.args()[0]);
                self.printed
                    .insert(launch.stdout.to_string(), json!(bytes).to_string());
                replies.push(exited(stream, 0));
            }
            "print" | "fill" => {
                let mut args = launch.argv.args();
                let mut text = String::new();
                if launch.argv.program() == "fill" {
                    text = "x".repeat(args[0].parse().unwrap());
                    args = &args[1..];
                }
                text.push_str(&args.join(" "));
                self.printed.insert(launch.stdout.to_string(), text);
                replies.push(exited(stream, 0));
            }
            _ => {
                self.running.insert(stream);
            }
        }
        false
    }

    fn worker(&mut self, launch: &Launch, stream: u32, replies: &mut Vec<(FromSandbox, Vec<u8>)>) {
        let stdout = match &launch.stdin {
            None => b"absent".to_vec(),
            Some(path) => match self.files.by_path[path.as_str()].as_slice() {
                [] => Vec::new(),
                bytes => serde_json::from_slice(bytes).unwrap(),
            },
        };
        self.files.by_path.insert(launch.stdout.to_string(), stdout);
        self.printed
            .insert(launch.stderr.to_string(), "worker diagnostic".to_owned());
        if launch.argv.args()[0] == "wait" {
            self.running.insert(stream);
        } else {
            let code = launch.argv.args()[0].parse().unwrap();
            replies.push(exited(stream, code));
        }
    }

    fn answered(
        &mut self,
        op: u32,
        reply: &OpReply,
        replies: &mut Vec<(FromSandbox, Vec<u8>)>,
    ) -> Option<bool> {
        let caller = self.caller.as_mut().filter(|caller| caller.op == op)?;
        if let Some(stream) = self.pending_start.take() {
            replies.push((FromSandbox::Done { stream }, Vec::new()));
        }
        Some(caller.answered(reply, replies))
    }

    fn kill(&mut self, stream: u32, command: u32, replies: &mut Vec<(FromSandbox, Vec<u8>)>) {
        if self.running.remove(&command) {
            let status = ExitStatus::Signal(9);
            let exited = FromSandbox::Exited {
                stream: command,
                status,
            };
            replies.push((exited, Vec::new()));
        }
        replies.push((FromSandbox::Done { stream }, Vec::new()));
    }
}

fn stall(launch: &Launch, shared: &Mutex<Status>) {
    let mut status = status(shared);
    status.stalled = true;
    let to = launch
        .argv
        .args()
        .first()
        .map(|seconds| seconds.parse().unwrap());
    status.stall_to = to.map(Duration::from_secs);
}

// Whether the sandbox has stalled, which it reads nothing more for, after it moves the clock as
// its stall says.
fn stalled(shared: &Mutex<Status>) -> bool {
    let status = status(shared);
    if let (true, Some(time), Some(to)) = (status.stalled, &status.time, status.stall_to) {
        time.reach(to);
    }
    status.stalled
}

// Stalls the sandbox once `caller` has played a `stall` step.
fn stall_after(caller: Option<&Caller>, shared: &Mutex<Status>) {
    if let Some(to) = caller.and_then(|caller| caller.stall) {
        let mut status = status(shared);
        status.stalled = true;
        status.stall_to = Some(to);
    }
}

fn serve(mut connection: Wire, model: bool, shared: &Mutex<Status>) {
    let (mut replies, mut crashed) = (Vec::<(FromSandbox, Vec<u8>)>::new(), false);
    let mut served = Served::default();
    let (freezing, mut frozen) = (status(shared).freezing, false);
    // A connection that ends, cleanly or not, ends the session, as a delete's does.
    while let Ok(Some((request, body))) = frame::read::<ToSandbox>(&mut connection) {
        // Its first request, which the gateway sends once it has noted when the container met.
        end_turn(shared);
        if stalled(shared) {
            // It reads nothing more, as a stuck `sandboxd`, and answers nothing; the connection
            // stays open, by the clone its status keeps until a delete shuts it down, so the
            // session's writes fill the connection's buffers.
            return;
        }
        match request {
            ToSandbox::Put { stream, dir, root } => {
                served.set_up = status(shared).set_ups.take();
                served.files.begin(stream, dir, root, &mut replies);
            }
            ToSandbox::Entry { entry, .. } => served.files.entry(entry),
            ToSandbox::Data { .. } => served.files.data(&body),
            ToSandbox::End { stream } => crashed = served.end(stream, &mut replies, shared),
            ToSandbox::Freeze { stream } => {
                let (reply, froze) = freezing.freeze(stream);
                frozen |= froze;
                replies.push((reply, Vec::new()));
            }
            ToSandbox::Start { stream, launch } => {
                if launch.argv.program() == "ops_before_started" {
                    served.pending_start = Some(stream);
                } else if frame::write(&mut connection, &FromSandbox::Done { stream }, &[]).is_err()
                {
                    return;
                }
                // The command can wait for the run to record its start before making an op.
                crashed = served.start(stream, &launch, model, &mut replies, shared);
            }
            ToSandbox::Kill { stream, command } => served.kill(stream, command, &mut replies),
            ToSandbox::Collect { stream, path } if freezing.changes(&path, frozen) => {
                let message =
                    format!("{path} changed while it was collected: freeze the sandbox first");
                replies.push((FromSandbox::Failed { stream, message }, Vec::new()));
            }
            ToSandbox::Collect { stream, path } => {
                collect(stream, &path, &mut served, &mut replies);
            }
            ToSandbox::OpReply { op, reply } => {
                let Some(next) = served.answered(op, &reply, &mut replies) else {
                    return;
                };
                crashed = next;
            }
            response @ (ToSandbox::ModelResponse { .. }
            | ToSandbox::ModelData { .. }
            | ToSandbox::ModelEnd { .. }) => {
                let heard = served
                    .caller
                    .as_mut()
                    .map(|caller| caller.heard(response, &body, &mut replies));
                // An answer to no model request in flight breaks the protocol, which ends the
                // session.
                let Some(Some(next)) = heard else { return };
                crashed = next;
            }
        }
        if served.caller.as_ref().is_some_and(|caller| caller.released)
            && let Some((stream, dir)) = served.held.take()
        {
            collect(stream, &dir, &mut served, &mut replies);
        }
        let caller = served.caller.as_ref();
        stall_after(caller, shared);
        let close = caller.and_then(|caller| caller.end) == Some(End::Close);
        if !sent(&mut connection, &mut served, &mut replies, (crashed, close)) {
            return;
        }
    }
}

// Sends what is queued, then plays the steps that waited for it to go out, and sends what they
// queue in turn.
fn sent(
    connection: &mut Wire,
    served: &mut Served,
    replies: &mut Vec<(FromSandbox, Vec<u8>)>,
    (mut crashed, close): (bool, bool),
) -> bool {
    loop {
        if !send(connection, replies, crashed, close) {
            return false;
        }
        let Some(caller) = (served.caller.as_mut()).filter(|caller| caller.flushing) else {
            return true;
        };
        caller.flushing = false;
        crashed = caller.next(replies);
    }
}

fn send(
    connection: &mut Wire,
    replies: &mut Vec<(FromSandbox, Vec<u8>)>,
    crashed: bool,
    close: bool,
) -> bool {
    // An op that goes out as the session ends goes out after reading has stopped, so that its
    // reply, which follows its arrival, can't be written, and that failure alone ends the
    // session: were the connection closed too, its end's reason would be whichever of the close
    // and the failed write the gateway saw first, which its threads race to, and the reply could
    // be written before the close, so that no failure of it is noted.
    let op_out = crashed
        && !close
        && (replies.iter()).any(|(reply, _)| matches!(reply, FromSandbox::Op { .. }));
    if op_out {
        let _ = connection.shutdown(Shutdown::Read);
    }
    for (reply, body) in replies.drain(..) {
        if frame::write(connection, &reply, &body).is_err() {
            return false;
        }
    }
    if crashed && !op_out {
        // A shutdown closes the connection for the clone its status keeps too.
        let _ = connection.shutdown(Shutdown::Both);
    }
    !crashed
}
