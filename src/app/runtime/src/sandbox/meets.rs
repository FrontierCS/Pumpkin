//! How a new sandbox meets the gateway, as its provider's [`Meeting`](provider::Meeting) says.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;
use std::{io, iter, panic, thread};

use carrier::{Dialer, Pending, Sockets, Wait};
use gateway::{Arrival, Session};
use placement::{ByProvider, Placed, Placement};
use provider::{
    CompanionDial, CompanionImage, Connected, Connects, Create, Created, Creator, ImageRef,
    ListenDials, Listened, Listens, Provider, SandboxId, UnixTime,
};
use schema::ir::{Companion, CompanionName, Container, Image, Name};
use schema::sandbox::SocketDial;
use schema::workflow::{CompanionId, ContainerId, OpPayloadLimit, RunnerId};
use stdx::time::Clock as _;

use super::{Hosting, Looks, Sandboxes, Which};
use crate::{Clock, Host, Stopped, interruption, log};

mod gathered;

use gathered::{Failure, gathered};

/// How a provider's sandboxes and the gateway meet ([`Meeting`](provider::Meeting)), with what the
/// run supplies for it.
#[derive(Clone, Copy)]
pub enum Meets<'p> {
    Sockets(&'p dyn Creator<SocketDial>),
    Dials(&'p dyn Listens, &'p Dialer),
    Connects(&'p dyn Connects),
}

pub type Companions<'p> = Vec<((CompanionId, &'p Companion), ImageRef)>;

pub struct Registrations {
    pub main: Pending,
    pub companions: Vec<(CompanionId, CompanionName, Pending)>,
}

impl Meets<'_> {
    pub fn known(self, create: &Create) -> Option<(SandboxId, UnixTime)> {
        match self {
            Self::Connects(connects) => Some((connects.id(create), connects.settled(create))),
            Self::Dials(..) | Self::Sockets(_) => None,
        }
    }

    pub fn said(self, id: &SandboxId) -> Option<String> {
        let Self::Connects(connects) = self else {
            return None;
        };
        Some(connects.said(id)).filter(|said| !said.is_empty())
    }

    /// Inner `Err` means the sandbox was created but cannot be met.
    pub fn create(
        self,
        sockets: &Sockets,
        create: &Create,
        companions: &Companions<'_>,
        tell: &dyn Fn(&str),
    ) -> Result<(Created, Result<Registrations, String>), String> {
        let issued = |error: io::Error| error.to_string();
        let alone = |created, main| {
            let companions = Vec::new();
            (created, Ok(Registrations { main, companions }))
        };
        match self {
            Self::Sockets(creator) => {
                let (dial, meeting) = sockets.issue(&create.name).map_err(issued)?;
                Ok(alone(creator.create(create, dial)?, meeting))
            }
            Self::Dials(listens, dialer) => dialed((listens, dialer), create, companions),
            Self::Connects(connects) => connected(connects, create, companions, tell),
        }
    }
}

fn connected(
    connects: &dyn Connects,
    create: &Create,
    companions: &Companions<'_>,
    tell: &dyn Fn(&str),
) -> Result<(Created, Result<Registrations, String>), String> {
    let images = companions.iter().map(|((_, companion), image)| {
        let (name, image) = (companion.name.clone(), image.clone());
        let user = companion.user;
        CompanionImage { name, image, user }
    });
    let interrupted = || interruption::signal().is_some();
    let Connected {
        main,
        companions: streams,
    } = connects.connect(create, &images.collect::<Vec<_>>(), &interrupted, tell)?;
    let joined = companions.iter().zip(streams);
    let joined = joined.map(|(((id, companion), _), stream)| {
        (*id, companion.name.clone(), Pending::connected(stream))
    });
    let registrations = Registrations {
        main: Pending::connected(main),
        companions: joined.collect(),
    };
    let created = Created {
        id: connects.id(create),
        phases: Vec::new(),
    };
    Ok((created, Ok(registrations)))
}

fn dialed(
    (listens, dialer): (&dyn Listens, &Dialer),
    create: &Create,
    companions: &Companions<'_>,
) -> Result<(Created, Result<Registrations, String>), String> {
    let issued = |error: io::Error| error.to_string();
    let (main, unreached) = dialer.issue().map_err(issued)?;
    let (mut dials, mut unrelayed) = (Vec::new(), Vec::new());
    for ((id, companion), image) in companions {
        let Companion {
            name,
            image: _,
            user,
            cwd: _,
            env: _,
        } = *companion;
        let (relayed, unreached) = dialer.relayed(name).map_err(issued)?;
        dials.push(CompanionDial {
            name: name.clone(),
            image: image.clone(),
            user: *user,
            relayed,
        });
        unrelayed.push((*id, name.clone(), unreached));
    }
    let dials = ListenDials {
        main,
        companions: dials,
    };
    let Listened {
        created,
        main,
        relay,
    } = listens.create(create, dials)?;
    let joined = (unrelayed.into_iter()).map(|(id, name, unreached)| {
        let relay = relay.clone().ok_or_else(|| {
            format!(
                "its create gave no relay, though it was given {} companions: expected the \
                 endpoint where its relay listens",
                companions.len()
            )
        })?;
        Ok((id, name, unreached.at(relay)))
    });
    let registrations = joined.collect::<Result<_, String>>();
    let registrations = registrations.map(|companions| Registrations {
        main: unreached.at(main),
        companions,
    });
    Ok((created, registrations))
}

pub struct Companioned(Vec<RunnerId>);

pub fn companioned(
    placed: &Placed,
    providers: &ByProvider<&dyn Provider>,
) -> Result<Companioned, String> {
    let workflow = placed.workflow();
    let mut companioned = Vec::new();
    for (_, session) in workflow.sessions() {
        let runner = session.runner;
        if workflow.runner(runner).companions().len() == 0 {
            continue;
        }
        let Placement {
            provider: on,
            class,
            startup: _,
        } = placed.placement(runner.role());
        match providers.get(on).meeting() {
            provider::Meeting::Listen(_) | provider::Meeting::Connected(_) => {}
            provider::Meeting::Local(_) => {
                return Err(format!(
                    "provider `{on}`'s class `{class}` holds companions, and its sandboxes can't \
                     meet the gateway with any: expected only a provider whose sandboxes can to \
                     offer companions"
                ));
            }
        }
        companioned.push(runner);
    }
    Ok(Companioned(companioned))
}

pub fn publish_companions<'p>(
    placed: &'p Placed,
    providers: &ByProvider<Hosting<'p>>,
    companioned: &Companioned,
) -> Result<BTreeMap<RunnerId, Companions<'p>>, Stopped> {
    let workflow = placed.workflow();
    let mut published = BTreeMap::new();
    for &runner in &companioned.0 {
        let declared: Vec<_> = workflow.runner(runner).companions().collect();
        let role = &workflow.sandbox(runner.role()).name;
        let on = &placed.placement(runner.role()).provider;
        let Hosting {
            provider,
            sandboxd,
            meets,
        } = providers.get(on);
        let publish = |interrupted: &dyn Fn() -> bool| match meets {
            Meets::Dials(listens, _) => {
                let images: Vec<Image> = (declared.iter())
                    .map(|(_, companion)| companion.image.clone())
                    .collect();
                listens.publish_companion_images(&images, sandboxd, interrupted)
            }
            Meets::Connects(_) | Meets::Sockets(_) => {
                let images = declared.iter().map(|(_, companion)| {
                    let (image, user) = (&companion.image, companion.user);
                    provider.publish_image(image, user, sandboxd, &[], interrupted)
                });
                images.collect()
            }
        };
        let references = interruption::publish(
            publish,
            format_args!(
                "publishing the images of role `{role}`'s companions on provider `{on}` failed"
            ),
        )?;
        if references.len() != declared.len() {
            let miscounted = format!(
                "provider `{on}` published {} images for role `{role}`'s {} companions: expected \
                 one for each",
                references.len(),
                declared.len()
            );
            return Err(miscounted.into());
        }
        published.insert(runner, declared.into_iter().zip(references).collect());
    }
    Ok(published)
}

/// The sessions of a sandbox's containers: `main`'s, and one for each companion that its role
/// declares, in that order.
pub struct Sessions<C> {
    pub main: Session<C>,
    companions: Vec<Session<C>>,
}

impl<C> Sessions<C> {
    pub fn companion(&mut self, id: CompanionId) -> &mut Session<C> {
        &mut self.companions[id.index()]
    }
}

/// How the meeting of one container went.
struct Opened<C> {
    /// When it met the gateway, if it did.
    met: Option<Duration>,
    /// Its session, set up, or why it has none.
    session: Result<Session<C>, Failure>,
}

/// The meeting of a companion: its thread, or how it went, once the thread has ended.
type Meeting<'scope, C> = Result<thread::ScopedJoinHandle<'scope, Opened<C>>, Opened<C>>;

const WATCH: Duration = Duration::from_millis(10);

/// What a container's session opens with. That is the limit on an op's payload, if it takes ops,
/// whether it takes model requests, and where its arrivals go, as what.
type Opens<T, W> = (Option<OpPayloadLimit>, bool, Sender<T>, W);

impl<H: Host> Sandboxes<'_, H> {
    /// Meets all containers concurrently; the first failure (including sandbox or session end)
    /// cancels the remaining waits and drops any opened sessions.
    pub fn meet<T: Send + 'static>(
        &self,
        (which, id, provider): (Which, &SandboxId, &dyn Provider),
        registrations: Registrations,
        (clock, by): (&H::Clock, Duration),
        (ops, model): (Option<OpPayloadLimit>, bool),
        arrivals: Sender<T>,
        wrap: impl Fn(ContainerId, Arrival) -> T + Clone + Send + 'static,
    ) -> Result<Sessions<H::Clock>, String> {
        let Registrations { main, companions } = registrations;
        let (sandbox, alone) = (which.name(), companions.is_empty());
        // Shared by the containers' threads. Each failure sets it. Each wait for a container reads
        // it, and ends once it is set. So the first failure ends the rest, and `gathered` returns
        // it, as errgroup returns the first error of its goroutines:
        // https://github.com/golang/sync/blob/7fc1605a5dde7535a0fc1770ca44238629ff29ac/errgroup/errgroup.go#L64-L83
        let stop = &AtomicBool::new(false);
        // One thread for each companion, so at most as many as the runner's sandbox holds, which
        // its provider's `fits` checked (`Role::companions`).
        let (main, companions, ended) = thread::scope(|scope| {
            let meeting: Vec<_> = (companions.into_iter())
                .map(|(id, name, meeting)| {
                    let container = ContainerId::Companion(id);
                    let opens = (None, false, arrivals.clone(), of(wrap.clone(), container));
                    let meet = {
                        let clock = clock.clone();
                        move || {
                            let accepted = accepted(meeting, (&clock, by), opens, (stop, || false));
                            let accepted =
                                accepted.map_err(|(error, stopped)| (error.to_string(), stopped));
                            set_up(accepted, (&clock, by), stop)
                        }
                    };
                    let thread = thread::Builder::new().name(format!("{sandbox}-{name}"));
                    let spawned = thread.spawn_scoped(scope, meet).map_err(|error| {
                        let unmet = format!("the thread that meets it didn't start: {error}");
                        set_up(Err((unmet, false)), (clock, by), stop)
                    });
                    (name, spawned)
                })
                .collect();
            let opens = (ops, model, arrivals, of(wrap, ContainerId::Main));
            let (looks, sandbox) = (Looks::new(clock), (&sandbox, id, provider, alone));
            let main = self.meet_main(sandbox, main, (clock, by), opens, (&looks, stop));
            self.watch((&looks, provider, id), main, meeting, (clock, stop))
        });
        if !alone {
            let companions = (companions.iter())
                .map(|(name, opened)| (Container::Companion(name.clone()), opened.met));
            let met = iter::once((Container::Main, main.met)).chain(companions);
            self.send(met_entries(&sandbox, met.collect()));
        }
        let companions = (companions.into_iter())
            .map(|(name, opened)| (name, opened.session))
            .collect();
        let (main, companions) = gathered(main.session, companions, ended)?;
        if let Some(gpus) = main.gpus() {
            self.send([log::Entry::Gpus(sandbox, gpus.to_vec())]);
        }
        Ok(Sessions { main, companions })
    }

    fn meet_main<T: Send + 'static>(
        &self,
        (sandbox, id, provider, alone): (&Name, &SandboxId, &dyn Provider, bool),
        meeting: Pending,
        (clock, by): (&H::Clock, Duration),
        opens: Opens<T, impl Fn(Arrival) -> T + Send + 'static>,
        (looks, stop): (&Looks<'_, H::Clock>, &AtomicBool),
    ) -> Opened<H::Clock> {
        // The wait ends also for a sandbox that its provider lists as ended, which will never
        // connect.
        let ended = || looks.ended(self.between_looks, || self.ended(provider, id));
        let accepted = accepted(meeting, (clock, by), opens, (stop, ended));
        if alone && let Ok((_, at)) = &accepted {
            let (sandbox, at) = (sandbox.clone(), *at);
            self.send([log::Entry::Met { sandbox, at }]);
        }
        let accepted = accepted.map_err(|(error, stopped)| {
            let reason = match looks.found() {
                (true, _) => "it ended before it met the gateway: expected its `sandboxd` to run \
                              until it connects"
                    .to_owned(),
                (false, Some(failed)) if error.kind() == io::ErrorKind::TimedOut => {
                    format!("{error}; the last list of its provider failed: {failed}")
                }
                (false, _) => error.to_string(),
            };
            (reason, stopped)
        });
        set_up(accepted, (clock, by), stop)
    }

    /// Waits for each of `meeting`, the meetings of a sandbox's companions, to end, and returns
    /// how each went, after `main`'s. While one still waits, it watches sandbox `id` of `provider`
    /// and each session that opened. A sandbox that its provider lists as ended fails the start, as
    /// the failure returned last, and sets `stop`.
    fn watch<'scope>(
        &self,
        (looks, provider, id): (&Looks<'_, H::Clock>, &dyn Provider, &SandboxId),
        mut main: Opened<H::Clock>,
        mut meeting: Vec<(CompanionName, Meeting<'scope, H::Clock>)>,
        (clock, stop): (&H::Clock, &AtomicBool),
    ) -> (Opened<H::Clock>, Met<H::Clock>, Option<Failure>) {
        let mut ended = None;
        loop {
            let settled = meeting.into_iter().map(|(name, meeting)| match meeting {
                Ok(thread) if thread.is_finished() => (name, Err(joined(thread))),
                meeting => (name, meeting),
            });
            meeting = settled.collect();
            // A failure, or a signal, ends each wait by itself.
            if meeting.iter().all(|(_, meeting)| meeting.is_err()) || stopped(stop) {
                break;
            }
            if looks.ended(self.between_looks, || self.ended(provider, id)) {
                let reason = "it ended before its companions met the gateway: expected it to \
                              run until each of them connects";
                // The list can't say when the sandbox ended. Its end ranks after a session's at the
                // same time.
                ended = Some(failed((reason.to_owned(), false), clock.now(), stop));
                break;
            }
            sessions_ended(&mut main, &mut meeting, stop);
            thread::sleep(WATCH);
        }
        // A session may have ended before what stopped the start, and between two looks.
        if stopped(stop) {
            sessions_ended(&mut main, &mut meeting, stop);
        }
        // A thread that still runs ends once its wait has read `stop`, or its set-up is answered.
        let joined = |meeting: Meeting<'scope, _>| meeting.map_or_else(|opened| opened, joined);
        let companions = meeting
            .into_iter()
            .map(|(name, meeting)| (name, joined(meeting)));
        (main, companions.collect(), ended)
    }
}

type Met<C> = Vec<(CompanionName, Opened<C>)>;

/// Fails the meeting of `main`, and of each ended one of `meeting`, whose session has ended. Each
/// fails at the time that its session saw the end, and sets `stop`.
fn sessions_ended<C>(
    main: &mut Opened<C>,
    meeting: &mut [(CompanionName, Meeting<'_, C>)],
    stop: &AtomicBool,
) {
    let opened = meeting
        .iter_mut()
        .filter_map(|(_, meeting)| meeting.as_mut().err());
    for opened in iter::once(main).chain(opened) {
        let end = (opened.session.as_ref().ok().and_then(Session::ended))
            .map(|(reason, at)| (format!("its session ended: {reason}"), at));
        if let Some((reason, at)) = end {
            opened.session = Err(failed((reason, false), at, stop));
        }
    }
}

fn joined<C>(thread: thread::ScopedJoinHandle<'_, Opened<C>>) -> Opened<C> {
    let opened = thread.join();
    opened.unwrap_or_else(|panic| panic::resume_unwind(panic))
}

/// A failure for `reason` at `at`, which sets `stop`. `stopped` says whether a stop ended the wait
/// that failed.
fn failed((reason, stopped): (String, bool), at: Duration, stop: &AtomicBool) -> Failure {
    stop.store(true, Ordering::Relaxed);
    Failure {
        reason,
        at,
        stopped,
    }
}

/// Whether a container's wait to meet the gateway ends now. It ends for a signal, and once the
/// meeting of another container of its sandbox has failed, which set `stop`.
fn stopped(stop: &AtomicBool) -> bool {
    interruption::signal().is_some() || stop.load(Ordering::Relaxed)
}

fn of<T>(
    wrap: impl Fn(ContainerId, Arrival) -> T + Send + 'static,
    container: ContainerId,
) -> impl Fn(Arrival) -> T + Send + 'static {
    move |arrival| wrap(container, arrival)
}

fn accepted<C: Clock + Send + Sync + 'static, T: Send + 'static>(
    meeting: Pending,
    (clock, by): (&C, Duration),
    (ops, model, arrivals, wrap): Opens<T, impl Fn(Arrival) -> T + Send + 'static>,
    (stop, ended): (&AtomicBool, impl Fn() -> bool),
) -> Result<(Session<C>, Duration), (io::Error, bool)> {
    // Distinguishes a stop from provider-reported sandbox exit.
    let told = Cell::new(false);
    let ends = || {
        if stopped(stop) {
            told.set(true);
            return true;
        }
        ended()
    };
    let left = || stdx::time::left(clock, by);
    let carried = meeting.connect(Wait {
        left: &left,
        stopped: &ends,
    });
    let session = carried
        .and_then(|carried| Session::open(carried, (clock, by), ops, model, arrivals, wrap, ends));
    let session = session.map_err(|error| (error, told.get()))?;
    Ok((session, clock.now()))
}

/// Sets up, by `by`, a time on `clock`, the session of a container that was accepted at a time,
/// or keeps why it wasn't. A failure sets `stop`.
fn set_up<C: Clock>(
    accepted: Result<(Session<C>, Duration), (String, bool)>,
    (clock, by): (&C, Duration),
    stop: &AtomicBool,
) -> Opened<C> {
    let met = accepted.as_ref().ok().map(|(_, at)| *at);
    let session = accepted.and_then(|(mut session, _)| match session.set_up(by) {
        Ok(()) => Ok(session),
        Err(reason) => Err((reason, false)),
    });
    let session = session.map_err(|failure| failed(failure, clock.now(), stop));
    Opened { met, session }
}

/// What the log is told of the meetings of `sandbox`'s containers, each with when it met, if it
/// did, in the order declared. That is a `container_met` for each that met, in the order of their
/// times, and of their declaration where two met at one time. The sandbox's `sandbox_met`
/// follows, at the last of those times, if every container met.
fn met_entries(sandbox: &Name, containers: Vec<(Container, Option<Duration>)>) -> Vec<log::Entry> {
    let count = containers.len();
    let mut met: Vec<(Container, Duration)> = (containers.into_iter())
        .filter_map(|(container, at)| Some((container, at?)))
        .collect();
    // Stable, so that containers that met at one time keep their declared order.
    met.sort_by_key(|(_, at)| *at);
    let last = met.last().filter(|_| met.len() == count).map(|(_, at)| *at);
    let each = met
        .into_iter()
        .map(|(container, at)| log::Entry::ContainerMet {
            sandbox: sandbox.clone(),
            container,
            at,
        });
    let sandbox_met = last.map(|at| log::Entry::Met {
        sandbox: sandbox.clone(),
        at,
    });
    each.chain(sandbox_met).collect()
}
