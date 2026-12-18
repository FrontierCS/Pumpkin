//! Stopping runs, and removing what a run that ended or was lost left on its providers.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use containerd_provider::Containerd;
use ec2::Ec2;
use modal::Modal;
use provider::{SandboxId, Sweep, Unusable};
use runtime::{Reaped, Record, Writer};
use rustix::process::{Pid, Signal};
use schema::ir::Name;
use serde::{Deserialize, Serialize};
use stdx::Context;

use crate::cli::Exit;
use crate::ending::{Printed, end};
use crate::workspace::Workspace;
use crate::{
    advise, cli, config, controller, counted, default_config, found, modal_helper, next, print,
    runs_dir, say,
};

pub(crate) const STOPPING: &str = "it ends once its sandboxes are deleted";

pub(crate) fn cancel(flags: cli::Cancel) -> Result<Exit, String> {
    let cli::Cancel {
        run,
        runs,
        controller,
        any_member,
    } = flags;
    if let Some((client, prefix)) = crate::client_of(&run, runs.as_ref(), controller)? {
        return controller::cancel(&client, prefix, any_member);
    }
    let (record, runs) = found(run, runs)?;
    let named = &next::At::Runs(runs);
    if signalled(&record)? {
        say(format_args!(
            "stopping run {}, recorded in {}: {STOPPING}",
            record.id(),
            record.dir().display()
        ));
    }
    let reached = Scope::Local.ended(&record)??.said(named)?;
    // Exit status reflects whether the run ended and every provider was reached.
    let ending = record.wait(|| {})?;
    end(&record, &ending, Printed::Nothing, named, record.args())?;
    if !reached {
        advise(
            "remove what it left once its provider can be reached",
            &next::reap(named),
        );
        return Ok(Exit::Partial);
    }
    Ok(Exit::Success)
}

pub(crate) fn signalled(record: &Record) -> Result<bool, String> {
    let id = record.id();
    let Some(pid) = record.driver()? else {
        return Ok(false);
    };
    // Reject PIDs <= 1 so kill never targets a process group, all processes, or init.
    let driver = i32::try_from(pid).ok().filter(|pid| *pid > 1);
    let Some(driver) = driver.and_then(Pid::from_raw) else {
        return Err(format!(
            "run {id}'s driver is process {pid}, which names no single process: expected one \
             above 1"
        ));
    };
    let sent = rustix::process::kill_process(driver, Signal::TERM);
    sent.context(format_args!(
        "signalling run {id}'s driver, process {pid}, failed"
    ))?;
    Ok(true)
}

/// Whose runs a reap serves: this machine's, or a client's on the controller, with the Modal
/// configuration file that the client sent, if any.
#[derive(Clone, Copy)]
pub(crate) enum Scope<'a> {
    Local,
    Controller(Option<&'a Path>),
}

/// Reaps ended or lost runs, leaving live runs to their drivers.
pub(crate) fn reap(flags: cli::Reap) -> Result<Exit, String> {
    let cli::Reap { runs, controller } = flags;
    if runs.is_none()
        && let Some(client) = config::client(None, controller.as_ref())?
    {
        return controller::reap(&client);
    }
    let (runs, absolute) = runs_dir(runs)?;
    let named = &next::At::Runs(absolute);
    let mut swept = ReapedRuns::default();
    Scope::Local.sweep(Path::new(&runs), |reaping| swept.said(reaping, named))?;
    Ok(swept.report(named))
}

impl Scope<'_> {
    pub(crate) fn ended(self, record: &Record) -> Result<Result<RunReaped, String>, String> {
        record.wait(|| {})?;
        Ok(reaped(record, &mut Reaching::new(self)))
    }

    pub(crate) fn sweep(
        self,
        runs: &Path,
        mut reported: impl FnMut(Reaping) -> Result<(), String>,
    ) -> Result<(), String> {
        let controller = matches!(self, Self::Controller(_));
        if controller && !runs.try_exists().context(runs.display())? {
            return Ok(());
        }
        let mut reaching = Reaching::new(self);
        for id in Record::names(runs)? {
            let dir = runs.join(&id);
            let mut swept = || -> Result<Option<Reaping>, String> {
                let path = dir.join("record.json");
                if !path.try_exists().context(path.display())? {
                    return Ok(None);
                }
                if controller {
                    let other = |build| {
                        Ok(Some(Reaping::Other {
                            id: id.clone(),
                            build,
                        }))
                    };
                    match runtime::writer(&dir)? {
                        Writer::This => {}
                        Writer::Other(build) => return other(Some(build)),
                        Writer::Older => return other(None),
                    }
                }
                let record = Record::open(&dir)?;
                if record.driver()?.is_some() {
                    return Ok(None);
                }
                // A run that left nothing, on providers all reached, has nothing to say.
                let run = reaped(&record, &mut reaching)?;
                let said =
                    run.left() || !run.reached() || !run.refused.is_empty() || run.failed.is_some();
                Ok(said.then_some(Reaping::Reaped(run)))
            };
            let reaping = match swept() {
                Ok(Some(reaping)) => reaping,
                Ok(None) => continue,
                Err(message) => Reaping::Unreaped {
                    id: id.clone(),
                    message,
                },
            };
            reported(reaping)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Reaping {
    Reaped(RunReaped),
    Unreaped { id: String, message: String },
    Other { id: String, build: Option<String> },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RunReaped {
    id: String,
    record: String,
    unreached: Vec<(Name, String)>,
    refused: Vec<(Name, String)>,
    sandboxes: Vec<(Name, Vec<String>)>,
    ended: Vec<(Name, String)>,
    sockets: Option<String>,
    lost: bool,
    failed: Option<String>,
}

impl RunReaped {
    fn left(&self) -> bool {
        let sandboxes = self.sandboxes.iter().any(|(_, ids)| !ids.is_empty());
        sandboxes || !self.ended.is_empty() || self.sockets.is_some() || self.lost
    }

    fn reached(&self) -> bool {
        self.unreached.is_empty()
    }

    pub(crate) fn said(self, at: &next::At) -> Result<bool, String> {
        self.say(at);
        if let Some(failed) = self.failed {
            return Err(failed);
        }
        if !self.refused.is_empty() {
            return Err(format!(
                "run {} can't be reaped, as said above: fix what it says, and reap again",
                self.id
            ));
        }
        Ok(self.unreached.is_empty())
    }

    fn say(&self, at: &next::At) {
        let Self {
            id,
            record,
            unreached,
            refused,
            sandboxes,
            ended,
            sockets,
            lost,
            failed: _,
        } = self;
        for (name, error) in refused {
            say(format_args!(
                "run {id}'s sandboxes on provider `{name}`, if it left any, can't be removed: \
                 {error}"
            ));
        }
        for (name, error) in unreached {
            say(format_args!(
                "run {id}'s sandboxes on provider `{name}`, if it left any, can't be \
                 removed, as it can't be reached: {error}; once it can be, `{}` removes \
                 them, and if it is gone for good, remove the record, {record}, to stop \
                 reaping it",
                next::reap(at),
            ));
        }
        for (name, ids) in sandboxes {
            if ids.is_empty() {
                continue;
            }
            let sandboxes = counted(ids.len(), "sandbox");
            say(format_args!(
                "run {id} left {sandboxes} on provider `{name}`, now removed: {}",
                ids.join(", ")
            ));
        }
        for (name, sandbox) in ended {
            say(format_args!(
                "run {id}'s sandbox {sandbox} on provider `{name}` had ended, as it isn't listed \
                 there now: what it left there is now removed"
            ));
        }
        if let Some(sockets) = sockets {
            say(format_args!(
                "run {id} left its socket directory, now removed: {sockets}"
            ));
        }
        if *lost {
            say(format_args!(
                "run {id} was lost, as its driver ended without an outcome.json: it is now recorded \
                 as failed"
            ));
        }
    }
}

#[derive(Default)]
pub(crate) struct ReapedRuns {
    unreaped: Vec<String>,
    unreached: Vec<String>,
    others: BTreeMap<String, Vec<String>>,
}

impl ReapedRuns {
    pub(crate) fn said(&mut self, reaping: Reaping, at: &next::At) -> Result<(), String> {
        match reaping {
            Reaping::Reaped(run) => {
                run.say(at);
                if let Some(failed) = &run.failed {
                    say(failed);
                    self.unreaped.push(run.id);
                    return Ok(());
                }
                if run.left() {
                    printed_id(&run.id)?;
                }
                if !run.refused.is_empty() {
                    self.unreaped.push(run.id);
                } else if !run.reached() {
                    self.unreached.push(run.id);
                }
            }
            Reaping::Unreaped { id, message } => {
                say(message);
                self.unreaped.push(id);
            }
            Reaping::Other { id, build } => {
                let writer = build.map_or_else(
                    || "an older pumpkin".to_owned(),
                    |build| format!("pumpkin {build}"),
                );
                self.others.entry(writer).or_default().push(id);
            }
        }
        Ok(())
    }

    pub(crate) fn report(self, at: &next::At) -> Exit {
        let Self {
            unreaped,
            unreached,
            others,
        } = self;
        for (writer, ids) in others {
            say(format_args!(
                "to reap runs made by {writer}, use that build: {}",
                ids.join(", ")
            ));
        }
        if !unreached.is_empty() {
            let runs = counted(unreached.len(), "run");
            say(format_args!(
                "{runs} ran on a provider that can't be reached, as said above: what each left \
             there may remain"
            ));
        }
        if !unreaped.is_empty() {
            let runs = counted(unreaped.len(), "run");
            say(format_args!(
                "{runs} can't be reaped, as said above: fix what each says, and reap again"
            ));
            advise("reap again", &next::reap(at));
            return Exit::Failure;
        }
        if !unreached.is_empty() {
            advise("reap again once it can be reached", &next::reap(at));
            return Exit::Partial;
        }
        Exit::Success
    }
}

fn printed_id(id: &str) -> Result<(), String> {
    print(format!("{id}\n").as_bytes()).context("printing a reaped run's id failed")
}

// Caches provider connections and parsed configs across runs during a sweep.
struct Reaching<'a> {
    reached: BTreeMap<Reachable, Result<Box<dyn Sweep>, Unusable>>,
    configurations: BTreeMap<PathBuf, Result<config::Execution, String>>,
    modal_config: Option<&'a Path>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Reachable {
    Containerd(containerd_provider::Recorded),
    Configured(PathBuf, Name, Remote),
}

/// What a provider recorded of itself, in the provider's own type, by the `runtime` that it names.
#[derive(Deserialize)]
#[serde(tag = "runtime", rename_all = "lowercase")]
enum Report {
    Containerd(containerd_provider::Recorded),
    Ec2(ec2::Recorded),
    Modal(modal::Recorded),
}

/// The report of a provider that a reap reaches through the configuration that ran the run.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Remote {
    Ec2(ec2::Recorded),
    Modal(modal::Recorded),
}

impl Remote {
    fn kind(&self) -> &'static str {
        match self {
            Self::Ec2(_) => "ec2",
            Self::Modal(_) => "modal",
        }
    }

    /// Reaches the provider that this report recorded as `provider`, which the configuration at
    /// `path` names `name`.
    fn connect(
        self,
        path: &Path,
        name: &Name,
        provider: &config::RemoteKind,
        modal_config: Option<&Path>,
    ) -> Result<Box<dyn Sweep>, Unusable> {
        let recorded = self.kind();
        match (self, provider) {
            (Self::Ec2(report), config::RemoteKind::Ec2 { settings, .. }) => {
                let reached = Ec2::reach(settings, &report)?;
                Ok(Box::new(reached))
            }
            (Self::Modal(report), config::RemoteKind::Modal { settings, .. }) => {
                let script = modal_helper().map_err(Unusable::Refused)?;
                let dir = Workspace::find().map_err(Unusable::Refused)?.modal();
                let reached = Modal::reach(settings, modal_config, &script, &dir, &report)?;
                Ok(Box::new(reached))
            }
            (Self::Modal(_), config::RemoteKind::Ec2 { .. }) => {
                Err(other_kind(path, name, "ec2", recorded))
            }
            (Self::Ec2(_), config::RemoteKind::Modal { .. }) => {
                Err(other_kind(path, name, "modal", recorded))
            }
        }
    }
}

fn other_kind(path: &Path, name: &Name, configured: &str, recorded: &str) -> Unusable {
    Unusable::Refused(format!(
        "the configuration that ran it, {}, names provider `{name}` of kind `{configured}`, but \
         the run recorded one of kind `{recorded}`: put its `[providers.{name}]` table back there, \
         as it was when the run ran",
        path.display()
    ))
}

impl<'a> Reaching<'a> {
    fn new(scope: Scope<'a>) -> Self {
        Self {
            reached: BTreeMap::new(),
            configurations: BTreeMap::new(),
            modal_config: match scope {
                Scope::Local => None,
                Scope::Controller(file) => file,
            },
        }
    }

    fn reach_containerd(&mut self, report: containerd_provider::Recorded) -> Reachable {
        let entry = self.reached.entry(Reachable::Containerd(report.clone()));
        entry.or_insert_with(|| Containerd::reach(&report).map(|reached| Box::new(reached) as _));
        Reachable::Containerd(report)
    }

    // Connects to the containerd that the report names, else to the provider of `name` in the
    // run's `--config`.
    fn reach(
        &mut self,
        record: &Record,
        name: &Name,
        report: &serde_json::Value,
    ) -> Result<Reachable, Unusable> {
        let report = Report::deserialize(report).map_err(|error| {
            Unusable::Refused(match runtime::writer(record.dir()) {
                Ok(Writer::Other(build)) => format!(
                    "pumpkin {build} made the run, and this build doesn't read its provider.json \
                     ({error}): reap it with that build"
                ),
                Ok(Writer::Older) => format!(
                    "an older pumpkin made the run, and this build doesn't read its provider.json \
                     ({error}): reap it with the build that ran it"
                ),
                Ok(Writer::This) | Err(_) => format!(
                    "provider.json doesn't identify the run's provider ({error}): put it back as \
                     the run wrote it"
                ),
            })
        })?;
        let remote = match report {
            Report::Containerd(report) => return Ok(self.reach_containerd(report)),
            Report::Ec2(report) => Remote::Ec2(report),
            Report::Modal(report) => Remote::Modal(report),
        };
        let path = run_config(record).map_err(Unusable::Refused)?;
        // Two runs with the same config path and provider name can require different accounts.
        let reachable = Reachable::Configured(path.clone(), name.clone(), remote.clone());
        if self.reached.contains_key(&reachable) {
            return Ok(reachable);
        }
        let read = (self.configurations.entry(path.clone())).or_insert_with(|| {
            let text = fs::read_to_string(&path).map_err(|error| {
                format!(
                    "the configuration that ran it, {}, can't be read ({error}): put it back \
                     there, as it was when the run ran",
                    path.display()
                )
            })?;
            let parsed = config::parse(&path, &text).map_err(|error| {
                format!("{error}: put the configuration back there as it was when the run ran")
            });
            parsed.map(|config| config.execution)
        });
        let execution = read
            .as_ref()
            .map_err(|error| Unusable::Refused(error.clone()))?;
        let missing = || {
            format!(
                "the configuration that ran it, {}, names no provider `{name}`: put its \
                 `[providers.{name}]` table back there, as it was when the run ran",
                path.display()
            )
        };
        let reached = match execution {
            config::Execution::Local { provider, .. } if provider == name => {
                Err(other_kind(&path, name, "containerd", remote.kind()))
            }
            config::Execution::Local { .. } => return Err(Unusable::Refused(missing())),
            config::Execution::Remote { providers, .. } => match providers.get(name) {
                None => return Err(Unusable::Refused(missing())),
                Some(provider) => remote.connect(&path, name, provider, self.modal_config),
            },
        };
        self.reached.insert(reachable.clone(), reached);
        Ok(reachable)
    }
}

fn run_config(record: &Record) -> Result<PathBuf, String> {
    let flags = record.args();
    let at = flags.iter().position(|flag| flag == "--config");
    match at.and_then(|at| flags.get(at + 1)) {
        Some(config) => Ok(PathBuf::from(config)),
        // `default_config` only fails when `HOME` is unset or empty.
        None => default_config().map_err(|_| {
            "its record names no `--config`, so it ran on the default configuration, which HOME \
             places, but HOME is unset or empty: set it as it was when the run ran"
                .to_owned()
        }),
    }
}

fn reaped(record: &Record, reaching: &mut Reaching<'_>) -> Result<RunReaped, String> {
    let id = record.id();
    let failed = |error| format!("run {id} can't be reaped: {error}");
    let reports = record.provider_reports().map_err(failed)?;
    let mut reachable = Vec::new();
    for (name, report) in &reports {
        reachable.push((name, reaching.reach(record, name, report)));
    }
    let mut providers = Vec::new();
    let mut unreached = Vec::new();
    let mut refused = Vec::new();
    for (name, reachable) in reachable {
        let reached = reachable.and_then(|reachable| match &reaching.reached[&reachable] {
            Ok(sweep) => Ok(sweep.as_ref()),
            Err(error) => Err(error.clone()),
        });
        // Note each provider that can't be used without aborting the sweep of other runs.
        match reached {
            Ok(sweep) => providers.push((name, sweep)),
            Err(Unusable::Unreached(error)) => unreached.push((name.clone(), error)),
            Err(Unusable::Refused(error)) => refused.push((name.clone(), error)),
        }
    }
    let mut run = RunReaped {
        id: id.to_owned(),
        record: record.dir().display().to_string(),
        unreached,
        refused,
        sandboxes: Vec::new(),
        ended: Vec::new(),
        sockets: None,
        lost: false,
        failed: None,
    };
    let reaped = match record.reap(&providers) {
        Ok(reaped) => reaped,
        Err(error) => {
            run.failed = Some(failed(error));
            return Ok(run);
        }
    };
    let Reaped {
        sandboxes,
        ended,
        sockets,
        lost,
        failed: unswept,
    } = reaped;
    let ids = |ids: Vec<SandboxId>| -> Vec<String> {
        ids.iter().map(|id| id.as_str().to_owned()).collect()
    };
    run.sandboxes = (sandboxes.into_iter())
        .map(|(name, sandboxes)| (name, ids(sandboxes)))
        .collect();
    run.ended = (ended.into_iter())
        .map(|(name, sandbox)| (name, sandbox.as_str().to_owned()))
        .collect();
    run.sockets = sockets.map(|sockets| sockets.display().to_string());
    run.lost = lost;
    run.failed = unswept.map(failed);
    Ok(run)
}
