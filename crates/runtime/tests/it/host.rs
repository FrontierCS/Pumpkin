//! A simulated host, [`SimHost`], whose clock moves only as its script says, so that a test
//! decides when the run's loop takes an input, when the loop stalls, and what time the run reads
//! then, with no real waiting. Its clock only moves forward, and a move ends every wait whose time
//! it reaches.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use runtime::{Clock, Host, Inbox};

// The longest a simulated host waits in real time for an input: one that its clock alone would
// bring never comes, so a wait this long is the test's bug.
const WATCHDOG: Duration = Duration::from_secs(60);

const SCRIPTED: &str = "the test to make every input the run waits on come, as its clock moves \
                        only by script";

// How long a wait on the clock blocks between its looks at it.
const LOOK: Duration = Duration::from_millis(10);

/// A host whose clock reads 0 from the run's start and never moves by itself: a [`LateTake`], a
/// [`Stall`], a call of [`SimHost::moving_to`]'s function or the simulated provider
/// ([`SimTime`]) moves it. A wait for a time to come takes an input as soon as one comes, or ends
/// once the clock reaches its time; then it takes what the inbox holds, without waiting, but for
/// the looks that the late take or [`SimHost::awaiting`] says wait. A wait that neither ends fails
/// after `WATCHDOG`.
pub(crate) struct SimHost {
    state: Arc<Mutex<State>>,
}

struct State {
    now: Duration,
    // The record of the run, which the script's conditions read.
    record: Option<PathBuf>,
    // The thread that started the run, which runs its loop.
    looping: Option<ThreadId>,
    late: Option<LateTake>,
    late_armed: bool,
    after_take: Option<fn()>,
    stalls: VecDeque<Stall>,
    first: Option<Arc<dyn Fill>>,
    // When the run started by the machine's clock, once it has.
    unix: SystemTime,
    // The move that a thread's reads of the clock make due.
    due: Option<Due>,
    // From when the next look at an inbox other than the loop's waits for an input.
    awaiting: Option<Duration>,
    // What the run log holds once the late input comes, and the time it moves the clock to.
    late_input: Option<(&'static str, Duration)>,
}

struct Due {
    thread: ThreadId,
    // The reads of the clock left until the move.
    reads: usize,
    // What the run log holds once the move comes.
    logged: Option<&'static str>,
    at: Duration,
}

/// A take comes late, after setup or the agent's initial ops query: once `behind`
/// more inputs are queued behind it, and at `at`, as if the loop had been busy until then. During
/// setup, it waits for its input whatever the time.
pub(crate) struct LateTake {
    pub(crate) behind: usize,
    pub(crate) at: Duration,
}

/// The loop's first read of the clock once the record holds `once` waits until `queued` inputs are
/// queued in its inbox, then moves the clock to `at`, as the machine may hold the loop while other
/// threads hand it what they observed.
pub(crate) struct Stall {
    pub(crate) once: InRecord,
    pub(crate) queued: usize,
    pub(crate) at: Duration,
}

/// What the run's record holds.
pub(crate) enum InRecord {
    /// The run log holds this in a line.
    Logged(&'static str),
    /// The record holds a file at this path.
    Kept(&'static str),
}

impl InRecord {
    fn in_record(&self, record: &Path) -> bool {
        match self {
            Self::Logged(part) => fs::read_to_string(record.join("log.jsonl"))
                .is_ok_and(|log| log.lines().any(|line| line.contains(part))),
            Self::Kept(path) => record.join(path).exists(),
        }
    }
}

impl SimHost {
    pub(crate) fn new() -> Self {
        let state = State {
            now: Duration::ZERO,
            record: None,
            looping: None,
            late: None,
            late_armed: false,
            after_take: None,
            stalls: VecDeque::new(),
            first: None,
            unix: UNIX_EPOCH,
            due: None,
            awaiting: None,
            late_input: None,
        };
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub(crate) fn during_setup(self, late: LateTake, after: fn()) -> Self {
        let mut state = stdx::unpoisoned(self.state.lock());
        state.late_armed = true;
        state.after_take = Some(after);
        drop(state);
        self.late_take(late)
    }

    pub(crate) fn late_take(self, late: LateTake) -> Self {
        stdx::unpoisoned(self.state.lock()).late = Some(late);
        self
    }

    /// Stalls the loop as `stall` says, after the stalls given before it.
    pub(crate) fn stall(self, stall: Stall) -> Self {
        stdx::unpoisoned(self.state.lock()).stalls.push_back(stall);
        self
    }

    /// Makes the first look at an inbox, other than the loop's, that ends once the clock reads `at`
    /// end with an input. A look that would end with none waits for one instead. The machine may
    /// run the thread that looks only once another thread has sent it one.
    pub(crate) fn awaiting(self, at: Duration) -> Self {
        stdx::unpoisoned(self.state.lock()).awaiting = Some(at);
        self
    }

    /// Makes an input come late, once the run log holds `logged` in a line. That is the next input
    /// that an inbox other than the loop's hands over: the clock moves to `at` before the look
    /// returns it. The machine may run the thread that looks only that late.
    pub(crate) fn late_input(self, logged: &'static str, at: Duration) -> Self {
        stdx::unpoisoned(self.state.lock()).late_input = Some((logged, at));
        self
    }

    /// Returns a function that moves the clock to `at` each time it is called.
    pub(crate) fn moving_to(&self, at: Duration) -> impl Fn() + Send + Sync + 'static {
        let state = Arc::clone(&self.state);
        move || stdx::unpoisoned(state.lock()).move_to(at)
    }

    /// The clock, for the simulated provider and its sandboxes to read and move.
    pub(crate) fn time(&self) -> SimTime {
        SimTime {
            state: Arc::clone(&self.state),
        }
    }

    /// Names `record` as the record of the run, which the script's conditions read.
    pub(crate) fn records(&self, record: &Path) {
        stdx::unpoisoned(self.state.lock()).record = Some(record.to_owned());
    }
}

impl Host for SimHost {
    type Clock = SimClock;

    fn start(&self) -> SimClock {
        let mut state = stdx::unpoisoned(self.state.lock());
        state.unix = SystemTime::now();
        state.looping = Some(thread::current().id());
        SimClock {
            state: Arc::clone(&self.state),
        }
    }
}

// A look scripted and never taken means that the run never reached the order its test forces.
impl Drop for SimHost {
    #[expect(clippy::panic, reason = "a test's bug fails the test")]
    fn drop(&mut self) {
        let state = stdx::unpoisoned(self.state.lock());
        let awaiting = state.awaiting;
        let late = state.late_input.is_some();
        let stalled = state.stalls.is_empty();
        let moved = state.due.is_none();
        drop(state);
        if thread::panicking() {
            return;
        }
        if let Some(at) = awaiting {
            panic!(
                "no look at an inbox other than the loop's ended once the clock read {at:?}: \
                 expected the run to reach the look that `SimHost::awaiting` armed"
            );
        }
        assert!(
            !late,
            "no inbox other than the loop's handed over an input once the run log held what arms \
             the late input: expected the run to reach the input that `SimHost::late_input` delays"
        );
        assert!(
            stalled,
            "the loop never read the clock once its record held what a stall awaits: \
             expected the run to record it"
        );
        assert!(
            moved,
            "a thread never read the clock as often as a scripted move awaits: expected the run to \
             reach it"
        );
    }
}

impl State {
    fn move_to(&mut self, at: Duration) {
        assert!(
            at >= self.now,
            "the simulated clock was moved back, from {:?} to {at:?}: expected a script that moves \
             it only forward",
            self.now
        );
        self.now = at;
    }
}

/// A simulated host's clock, as the simulated provider and its sandboxes read and move it.
#[derive(Clone)]
pub(crate) struct SimTime {
    state: Arc<Mutex<State>>,
}

impl SimTime {
    pub(crate) fn now(&self) -> Duration {
        stdx::unpoisoned(self.state.lock()).now
    }

    /// Moves the clock to `at`, which a script never puts behind it.
    pub(crate) fn move_to(&self, at: Duration) {
        stdx::unpoisoned(self.state.lock()).move_to(at);
    }

    /// Moves the clock to `at` once this thread has read it `reads` more times, after the last of
    /// them and once the run log holds `logged` in a line, if given, as the machine may run other
    /// threads only once it has.
    pub(crate) fn moving_after_reads(
        &self,
        reads: usize,
        logged: Option<&'static str>,
        at: Duration,
    ) {
        stdx::unpoisoned(self.state.lock()).due = Some(Due {
            thread: thread::current().id(),
            reads,
            logged,
            at,
        });
    }

    /// Moves the clock to `at`, unless it is past it already.
    pub(crate) fn reach(&self, at: Duration) {
        let mut state = stdx::unpoisoned(self.state.lock());
        state.now = state.now.max(at);
    }

    /// Waits until the clock reaches `at`, which only another thread can move it to.
    pub(crate) fn wait_until(&self, at: Duration) {
        let waited = Instant::now();
        while self.now() < at {
            assert!(
                waited.elapsed() < WATCHDOG,
                "a wait on the simulated clock for {at:?} lasted {WATCHDOG:?}: expected the test \
                 to move the clock there"
            );
            thread::sleep(LOOK);
        }
    }

    /// The time on this clock that `unix`, a time by the machine's clock that the run gave as the
    /// time left from now, names: none past now if it has passed.
    pub(crate) fn of_unix(&self, unix: Duration) -> Duration {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        self.now() + unix.saturating_sub(now)
    }

    /// The Unix time that the clock reads now, as the run's start by the machine's clock and the
    /// clock's time since.
    pub(crate) fn unix(&self) -> SystemTime {
        let state = stdx::unpoisoned(self.state.lock());
        state.unix + state.now
    }
}

#[derive(Clone)]
pub(crate) struct SimClock {
    state: Arc<Mutex<State>>,
}

impl SimClock {
    // Takes the loop's next stall, if its record holds what it awaits.
    fn stall(&self) {
        let mut state = stdx::unpoisoned(self.state.lock());
        if state.looping != Some(thread::current().id()) {
            return;
        }
        let Some(record) = state.record.clone() else {
            return;
        };
        let stall = (state.stalls).pop_front_if(|stall| stall.once.in_record(&record));
        let first = state.first.clone();
        // Without the lock, so that the run's other threads read the clock as they hand the loop
        // its inputs.
        drop(state);
        if let Some(Stall { queued, at, .. }) = stall {
            #[expect(clippy::expect_used, reason = "a test's bug fails the test")]
            first
                .expect("a stall comes once the run's clock has made the loop's inbox")
                .fill(
                    queued,
                    "the test to make every input the stall waits on come into the loop's inbox, \
                     which the host takes to be the inbox the clock made first",
                );
            stdx::unpoisoned(self.state.lock()).move_to(at);
        }
    }
}

impl stdx::time::Clock for SimClock {
    fn now(&self) -> Duration {
        self.stall();
        let mut state = stdx::unpoisoned(self.state.lock());
        let now = state.now;
        let read = |due: &mut Due| {
            if due.thread == thread::current().id() {
                due.reads -= 1;
            }
            due.reads == 0
        };
        if let Some(Due { logged, at, .. }) = state.due.take_if(read) {
            let record = state.record.clone();
            // Without the lock, so that the loop reads the clock as it logs.
            drop(state);
            if let Some(part) = logged {
                #[expect(clippy::expect_used, reason = "a test's bug fails the test")]
                crate::sim::logged(&record.expect("a run names its record"), part);
            }
            stdx::unpoisoned(self.state.lock()).move_to(at);
        }
        now
    }

    fn realtime(&self) -> SystemTime {
        let state = stdx::unpoisoned(self.state.lock());
        state.unix + state.now
    }

    // A move of the clock ends no wait on the machine's timers, which looks again this often.
    fn look(&self) -> Option<Duration> {
        Some(LOOK)
    }
}

impl Clock for SimClock {
    type Inbox<T: Send + 'static> = SimInbox<T>;

    fn inbox<T: Send + 'static>(&self) -> SimInbox<T> {
        let (sender, receiver) = mpsc::channel();
        let queue = Arc::new(Mutex::new(Queue {
            receiver,
            behind: VecDeque::new(),
        }));
        let mut state = stdx::unpoisoned(self.state.lock());
        let loops = state.first.is_none();
        if loops {
            state.first = Some(Arc::clone(&queue) as Arc<dyn Fill>);
        }
        SimInbox {
            clock: self.clone(),
            queue,
            sender,
            loops,
        }
    }
}

pub(crate) struct SimInbox<T> {
    clock: SimClock,
    queue: Arc<Mutex<Queue<T>>>,
    // Kept, so that the inbox never disconnects, whoever else holds a sender.
    sender: Sender<T>,
    // Whether it is the loop's inbox, the first that the clock made.
    loops: bool,
}

struct Queue<T> {
    receiver: Receiver<T>,
    behind: VecDeque<T>,
}

trait Fill: Send + Sync {
    fn fill(&self, queued: usize, expected: &str);
}

impl<T: Send> Fill for Mutex<Queue<T>> {
    fn fill(&self, queued: usize, expected: &str) {
        if queued == 0 {
            return;
        }
        let mut queue = stdx::unpoisoned(self.lock());
        while queue.behind.len() < queued {
            let next = queue.received(expected);
            queue.behind.push_back(next);
        }
    }
}

impl<T: Send> Inbox<T> for SimInbox<T> {
    fn sender(&self) -> Sender<T> {
        self.sender.clone()
    }

    fn wait(&mut self, until: Duration) -> Option<T> {
        self.next(Some(until))
    }

    fn take(&mut self) -> Option<T> {
        self.next(None)
    }
}

impl<T: Send> SimInbox<T> {
    // Takes the next input: waiting for one if the late take says so, else until the clock
    // reaches `until`, if given, and then taking what the inbox holds. So a move of the clock
    // ends the wait, as Kubernetes' `FakeClock` fires each waiter whose time has passed:
    // https://github.com/kubernetes/utils/blob/ca04ba58ecab621c984998618739fbafa14398ad/clock/testing/fake_clock.go#L175-L222
    fn next(&mut self, until: Option<Duration>) -> Option<T> {
        let held = self.during_setup();
        let mut queue = stdx::unpoisoned(self.queue.lock());
        let input = match queue.behind.pop_front() {
            Some(input) => input,
            None if held => queue.received(SCRIPTED),
            None => {
                let waited = Instant::now();
                loop {
                    // Read past `SimClock::now`, which may stall the loop and fill this queue
                    // under the lock held here, and counts only the run's own reads.
                    let now = stdx::unpoisoned(self.clock.state.lock()).now;
                    let due = until.is_none_or(|until| now >= until);
                    let next = if due {
                        queue.receiver.try_recv().map_err(|error| match error {
                            TryRecvError::Empty => RecvTimeoutError::Timeout,
                            TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                        })
                    } else {
                        queue.receiver.recv_timeout(LOOK)
                    };
                    match next {
                        Ok(input) => {
                            self.disarmed();
                            break input;
                        }
                        Err(RecvTimeoutError::Timeout) if due => {
                            if self.disarmed() {
                                break queue.received(SCRIPTED);
                            }
                            return None;
                        }
                        Err(RecvTimeoutError::Timeout) => assert!(
                            waited.elapsed() < WATCHDOG,
                            "the simulated host waited {WATCHDOG:?} for an input or a move of \
                             its clock that never came: expected {SCRIPTED}"
                        ),
                        Err(RecvTimeoutError::Disconnected) => disconnected(),
                    }
                }
            }
        };
        drop(queue);
        self.came_late();
        Some(self.late(input))
    }

    fn late(&mut self, input: T) -> T {
        let mut state = stdx::unpoisoned(self.clock.state.lock());
        let record = state.record.clone();
        let asked = || {
            (record.as_deref()).is_some_and(|record| {
                InRecord::Logged(r#""request":{"kind":"ops"}"#).in_record(record)
            })
        };
        if state.late.is_some() && !state.late_armed && asked() {
            state.late_armed = true;
        }
        if !state.late_armed {
            return input;
        }
        let late = state.late.take();
        let after = state.after_take.take();
        drop(state);
        let Some(LateTake { behind, at }) = late else {
            return input;
        };
        // Without the clock's lock, so that the run's other threads read the clock as they wait.
        self.queue.fill(behind, SCRIPTED);
        stdx::unpoisoned(self.clock.state.lock()).move_to(at);
        if let Some(after) = after {
            after();
        }
        input
    }
}

impl<T> SimInbox<T> {
    // Moves the clock, if this input is the one that `SimHost::late_input` makes late.
    fn came_late(&self) {
        let mut state = stdx::unpoisoned(self.clock.state.lock());
        let record = state.record.clone();
        let armed = |(logged, _): &mut (&'static str, Duration)| {
            (record.as_deref()).is_some_and(|record| InRecord::Logged(logged).in_record(record))
        };
        if !self.loops
            && let Some((_, at)) = state.late_input.take_if(armed)
        {
            state.move_to(at);
        }
    }

    // Disarms the look that `SimHost::awaiting` armed if this look, ending now, is it. Returns
    // whether it did.
    fn disarmed(&self) -> bool {
        let mut state = stdx::unpoisoned(self.clock.state.lock());
        let now = state.now;
        !self.loops && state.awaiting.take_if(|at| now >= *at).is_some()
    }

    // Whether a late take during setup, which waits for its input whatever the time, is next.
    fn during_setup(&self) -> bool {
        let state = stdx::unpoisoned(self.clock.state.lock());
        state.late_armed && state.after_take.is_some() && state.late.is_some()
    }
}

impl<T> Queue<T> {
    fn received(&self, expected: &str) -> T {
        match self.receiver.recv_timeout(WATCHDOG) {
            Ok(input) => input,
            #[expect(clippy::panic, reason = "a test's bug fails the test")]
            Err(RecvTimeoutError::Timeout) => panic!(
                "the simulated host waited {WATCHDOG:?} for an input that never came: expected \
                 {expected}"
            ),
            Err(RecvTimeoutError::Disconnected) => disconnected(),
        }
    }
}

fn disconnected() -> ! {
    unreachable!(
        "an inbox disconnected, though it holds a sender of its own, so its channel can't \
         disconnect"
    )
}
