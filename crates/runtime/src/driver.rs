use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use carrier::attested::Listener;
use carrier::tunnel::Dialer;
use decision::Outcome;
use placement::{ByProvider, Placed};
use provider::{Provider, Reservation, RunTag, UnixTime};
use route::Serving;
use schema::ir::{Label, ModelName};
use schema::workflow::{ByRole, RoleId};
use stdx::time::Clock;

use crate::budget::Budget;
pub use crate::host::{Durable, Host, System};
use crate::log::Log;
pub use crate::log::{
    AgentEnd, AgentSpan, CallEnd, CallOf, CallSpan, CallStart, Closed, Cost, DriverUse, JobUse,
    LeaseSpan, LogFold, ModelUse, Part, Place, PlaceUse, Priced, Progress, Readout, Sandbox,
    SandboxStart, SharedSpan, StartPhase, StartedOver, TakenLine, TokensCost, Unread, Used, Work,
};
pub use crate::model::{KeptPart, KeptRequest};
pub use crate::read_error::ReadError;
pub use crate::record::{
    BUILD, Build, Ending, Reaped, Record, RouteEntry, Writer, ir_json, minted, named, new_id,
    writer,
};
use crate::record::{Lock, Payloads};
pub use crate::sandbox::fits;
use crate::sandbox::{Capable, Published, Sandboxes, capable};
use crate::task::Bodies;
use crate::{
    Budgets, ModelRoutes, Stopped, TokenPrices, execution, failed_also, interruption, log, model,
    record, sandbox, sources,
};

/// What a run's record holds beyond its workflow: the arguments that started the run, what each
/// model's tokens cost, and the text of each file that the workflow's evaluation read, by its
/// label.
#[derive(Clone, Copy)]
pub struct Recorded<'a> {
    pub args: &'a [String],
    pub prices: &'a BTreeMap<ModelName, TokenPrices>,
    pub sources: &'a BTreeMap<Label, String>,
}

/// A run whose providers have reserved room for it and whose record exists, ready to
/// [`execute`](Run::execute).
pub struct Run<'r, H> {
    host: &'r H,
    placed: Placed,
    providers: ByProvider<&'r dyn Provider>,
    capable: Capable<'r>,
    routes: ByRole<Vec<Serving>>,
    budgets: Budgets,
    prices: &'r BTreeMap<ModelName, TokenPrices>,
    id: RunTag,
    dir: PathBuf,
    lock: Lock,
    reserved: ByProvider<Reservation>,
}

impl<'r, H: Host> Run<'r, H> {
    /// Reserves room on each provider, then begins the record under `runs`, so that a run that
    /// doesn't fit leaves no record.
    ///
    /// # Errors
    ///
    /// Fails, before any record is made, if a role's route has no serving, a provider can't
    /// reserve, `runs` isn't safe from other users, or `id` is taken.
    pub fn prepare(
        host: &'r H,
        placed: Placed,
        providers: ByProvider<&'r dyn Provider>,
        runs: &Path,
        id: RunTag,
        models: ModelRoutes<'_>,
        recorded: Recorded<'r>,
    ) -> Result<Self, String> {
        let Recorded {
            args,
            prices,
            sources,
        } = recorded;
        let ModelRoutes { servings, budgets } = models;
        let routes = model::routes(placed.workflow(), servings)?;
        let capable = capable(&placed, &providers)?;
        let reserved = sandbox::reserve(&placed, |name, phases| {
            providers.get(name).reserve(&id, phases)
        })?;
        let (dir, lock) = record::create(host, runs, id.as_str(), args)?;
        record::write_ir(host, &dir, placed.workflow())?;
        sources::write(host, &dir, sources)?;
        Ok(Self {
            host,
            placed,
            providers,
            capable,
            routes,
            budgets,
            prices,
            id,
            dir,
            lock,
            reserved,
        })
    }

    pub fn id(&self) -> &str {
        self.id.as_str()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Writes `outcome.json` before releasing the providers' reservations and the record lock.
    /// Calls `started` once before starting the clock or the first role, and `used` once
    /// after the run's last act to record its usage.
    ///
    /// # Errors
    ///
    /// Stops on a signal. Fails if a private provider lacks a listener, `started` fails, the run is
    /// live at its hard end, or the final target's model provider refuses its key. A cleanup error
    /// can also fail this call after the record holds a verdict.
    pub fn execute(
        self,
        sandboxd: &Path,
        private: Option<Listener>,
        dialer: &Dialer,
        bodies: &Bodies<'_>,
        started: impl FnOnce() -> Result<(), String>,
        used: impl FnOnce() -> DriverUse,
    ) -> Result<Outcome, Stopped> {
        let log::Report { outcome, usage } = self
            .run_on(sandboxd, (private, dialer), bodies, started)
            .unwrap_or_else(|error| log::Report {
                outcome: Err(error),
                usage: None,
            });
        let mut recorded = log::outcome_json(self.placed.workflow(), outcome.as_ref());
        if let Some(usage) = usage {
            recorded["usage"] = usage;
        }
        // The run's calls, leases and model exchanges have ended, and its providers are swept. So
        // the figures cover all that the run did but the write of its outcome.
        recorded["driver"] = log::driver_json(&used());
        let written = record::finish(self.host, &self.dir, recorded);
        // Released before the lock, which `pumpkin wait` follows, so that a run it saw end holds
        // nothing.
        drop(self.reserved);
        drop(self.lock);
        failed_also(outcome, written)
    }

    fn run_on(
        &self,
        sandboxd: &Path,
        (private, dialer): (Option<Listener>, &Dialer),
        bodies: &Bodies<'_>,
        started: impl FnOnce() -> Result<(), String>,
    ) -> Result<log::Report, Stopped> {
        interruption::check()?;
        let (core, actions) = decision::Core::start(&self.placed);
        let host = self.host;
        let provided = record::provided(&self.placed, &self.providers, &self.routes, self.prices);
        record::write_json(host, &self.dir, "provider.json", &provided)?;
        let mut journal =
            record::claim::Disk::open(host, &self.dir, ownership::Writer::new(self.id.as_str()))?;
        let (published, published_assets) = Published::create(
            |launch, fill| execution::fill(&self.id, launch, fill, &mut journal),
            &self.providers,
            &self.placed,
            &self.capable,
            sandboxd,
            private.as_ref(),
            &self.dir,
        )?;
        let plans = published.plans(&self.id, &self.placed)?;
        // A run interrupted as it publishes never starts, so nothing tells of a start that the
        // signal then undoes.
        interruption::check()?;
        started()?;
        let clock = host.start();
        let unix = UnixTime::of(clock.realtime())?;
        let mut sandboxes = Sandboxes::new(
            published,
            &self.id,
            &self.placed,
            &self.dir,
            host,
            dialer,
            journal,
        );
        let log = Log::create(host, clock.clone(), &self.dir, published_assets)?;
        let mut runtime = Runtime {
            host,
            placed: &self.placed,
            routes: &self.routes,
            budgets: self.budgets.unspent(),
            dir: &self.dir,
            clock,
            unix_start: unix,
            log,
            payloads: Payloads::create(host, &self.dir)?,
        };
        // Both log.jsonl and payloads/ must survive the first durable event.
        record::sync_dir(host, &self.dir)?;
        runtime
            .log
            .start(self.placed.workflow(), unix, core.hard_end(), &actions)?;
        let outcome = execution::run(
            &mut runtime,
            &mut sandboxes,
            bodies,
            plans,
            private,
            core,
            actions,
        );
        let outcome = runtime.note_interrupt(outcome);
        let outcome = failed_also(outcome, runtime.settle(sandboxes.logged));
        Ok(runtime.log.finish(&self.dir, outcome))
    }
}

pub(crate) struct Runtime<'r, H: Host> {
    pub(crate) host: &'r H,
    pub(crate) placed: &'r Placed,
    pub(crate) routes: &'r ByRole<Vec<Serving>>,
    pub(crate) budgets: BTreeMap<RoleId, Budget<'r>>,
    pub(crate) dir: &'r Path,
    pub(crate) clock: H::Clock,
    pub(crate) unix_start: UnixTime,
    pub(crate) log: Log<'r, H>,
    pub(crate) payloads: Payloads<'r, H>,
}

impl<H: Host> Runtime<'_, H> {
    fn note_interrupt<T>(&mut self, result: Result<T, Stopped>) -> Result<T, Stopped> {
        if let Err(interrupted @ Stopped::Interrupted(_)) = &result {
            let noted = self.log.note(&format!("the run {interrupted}"));
            return failed_also(result, noted);
        }
        result
    }

    fn settle(&mut self, logged: Vec<log::Entry>) -> Result<(), String> {
        if !self.log.incomplete() {
            for entry in logged {
                self.log.entry(entry)?;
            }
        }
        Ok(())
    }
}
