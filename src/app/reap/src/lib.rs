use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use containerd_provider::Containerd;
use provider::{Each, Found, Listed, RunTag, SandboxId, Sweep, Tell, Unusable};
use provider_programs::Recorded;
use runtime::{ReadError, Reaped, Record, Writer};
use rustix::process::{Pid, Signal};
use schema::ir::Name;
use schema::words::counted;
use serde::{Deserialize, Serialize};
use serde_json::json;
use stdx::Context;
use voice::{Exit, advise, next, print, say};

pub const STOPPING: &str = "it ends once its sandboxes are deleted";
pub const WAITS: &str = "see what that waits for";

pub fn signalled(record: &Record) -> Result<bool, String> {
    let id = record.id();
    let Some(pid) = record.driver()? else {
        return Ok(false);
    };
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

pub enum Scope<'a> {
    Local,
    Controller {
        /// Those that a client sends again for providers of its own, each by its provider and the
        /// setting that tells the program its path, as a job's go with the job.
        files: BTreeMap<(Name, Name), &'a Path>,
        /// The client's own runs. By its login, the program of another member's would look in
        /// another place, and take a sandbox that runs on for gone.
        own: BTreeSet<String>,
    },
}

impl Scope<'_> {
    pub fn ended(self, record: &Record) -> Result<Result<RunReaped, String>, String> {
        record.wait(|| {})?;
        Ok(reaped(record, &mut Reaching::new(self)))
    }

    pub fn sweep(
        self,
        runs: &Path,
        mut reported: impl FnMut(Reaping) -> Result<(), String>,
    ) -> Result<(), String> {
        let controller = matches!(self, Self::Controller { .. });
        let mut reaching = Reaching::new(self);
        for id in Record::names(runs)? {
            let dir = runs.join(&id);
            let mut swept = || -> Result<Option<Reaping>, String> {
                let path = dir.join("record.json");
                if !path.try_exists().context(path.display())? {
                    return Ok(None);
                }
                let opened = Record::open(&dir);
                if controller || matches!(opened, Err(ReadError::Form(_))) {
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
                let record = opened?;
                if record.driver()?.is_some() {
                    return Ok(None);
                }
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
pub enum Reaping {
    Reaped(RunReaped),
    Unreaped { id: String, message: String },
    Other { id: String, build: Option<String> },
}

#[derive(Serialize, Deserialize)]
pub struct RunReaped {
    id: String,
    record: String,
    unreached: Vec<(Name, String)>,
    refused: Vec<(Name, String)>,
    sandboxes: Vec<(Name, Vec<String>)>,
    ended: Vec<(Name, String)>,
    found: Vec<(Name, String, String)>,
    absent: Vec<(Name, String)>,
    sockets: Option<String>,
    lost: bool,
    failed: Option<String>,
}

impl RunReaped {
    fn left(&self) -> bool {
        let sandboxes = self.sandboxes.iter().any(|(_, ids)| !ids.is_empty());
        let known = !self.ended.is_empty() || !self.found.is_empty() || !self.absent.is_empty();
        sandboxes || known || self.sockets.is_some() || self.lost
    }

    fn reached(&self) -> bool {
        self.unreached.is_empty()
    }

    pub fn said(self, at: &next::At) -> Result<bool, String> {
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
            found,
            absent,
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
        for (name, sandbox, state) in found {
            say(format_args!(
                "run {id} left sandbox {sandbox} on provider `{name}`, now removed: {state}"
            ));
        }
        for (name, sandbox) in absent {
            say(format_args!(
                "nothing was found of run {id}'s sandbox {sandbox} on provider `{name}`: it was \
                 removed before, or never made"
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
pub struct ReapedRuns {
    unreaped: Vec<String>,
    unreached: Vec<String>,
    others: BTreeMap<String, Vec<String>>,
}

impl ReapedRuns {
    pub fn said(&mut self, reaping: Reaping, at: &next::At) -> Result<(), String> {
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

    pub fn report(self, at: &next::At) -> Exit {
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

struct Reaching<'a> {
    reached: BTreeMap<Reachable, Result<Box<dyn Sweep>, Unusable>>,
    files: BTreeMap<(Name, Name), &'a Path>,
    /// On a controller alone.
    own: Option<BTreeSet<String>>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Reachable {
    Containerd(containerd_provider::Recorded),
    Program(String),
    Nothing,
}

/// A program of which a run left nothing. The run's record names each sandbox there before it
/// exists, so nobody has to ask the program, which this machine may not have.
struct NothingLeft;

impl Sweep for NothingLeft {
    fn delete(&self, _run: &RunTag, _ids: &[SandboxId], _tell: &Tell<'_>, _each: &mut Each<'_>) {}

    fn list(&self, _run: &RunTag) -> Result<Vec<Listed>, String> {
        Ok(Vec::new())
    }
}

#[derive(Deserialize)]
#[serde(tag = "runtime", rename_all = "lowercase")]
enum Report {
    Containerd(containerd_provider::Recorded),
    Program {},
}

fn unread(record: &Record, error: &serde_json::Error) -> Unusable {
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
            "provider.json doesn't identify the run's provider ({error}): put it back as the run \
             wrote it, or reap it with the build that ran it"
        ),
    })
}

impl<'a> Reaching<'a> {
    fn new(scope: Scope<'a>) -> Self {
        let (files, own) = match scope {
            Scope::Local => (BTreeMap::new(), None),
            Scope::Controller { files, own } => (files, Some(own)),
        };
        Self {
            reached: BTreeMap::new(),
            files,
            own,
        }
    }

    fn reach_containerd(&mut self, report: containerd_provider::Recorded) -> Reachable {
        let entry = self.reached.entry(Reachable::Containerd(report.clone()));
        entry.or_insert_with(|| Containerd::reach(&report).map(|reached| Box::new(reached) as _));
        Reachable::Containerd(report)
    }

    fn reach_program(
        &mut self,
        record: &Record,
        name: &Name,
        mut recorded: Recorded,
    ) -> Result<Reachable, Unusable> {
        let own = self.own.as_ref().map(|own| own.contains(record.id()));
        for (setting, path) in &mut recorded.files {
            let sent = self.files.get(&(name.clone(), setting.clone()));
            match (own, sent) {
                (Some(true), Some(sent)) => *path = sent.to_path_buf(),
                (Some(false), _) if !path.exists() => {
                    return Err(Unusable::Unreached(format!(
                        "only the member whose run it is has its `{setting}`: have them reap"
                    )));
                }
                _ => {}
            }
        }
        let reachable = Reachable::Program(json!(recorded).to_string());
        let entry = self.reached.entry(reachable.clone());
        entry.or_insert_with(|| {
            let reached = recorded.program(&record.programs())?.reached()?;
            Ok(Box::new(reached))
        });
        Ok(reachable)
    }

    fn reach(
        &mut self,
        record: &Record,
        name: &Name,
        recorded: &serde_json::Value,
    ) -> Result<Reachable, Unusable> {
        let unread = |error| unread(record, &error);
        match Report::deserialize(recorded).map_err(unread)? {
            Report::Containerd(report) => Ok(self.reach_containerd(report)),
            Report::Program {} if record.leaves(name).map_err(Unusable::Refused)? => {
                let recorded = Recorded::deserialize(recorded).map_err(unread)?;
                self.reach_program(record, name, recorded)
            }
            Report::Program {} => {
                let nothing = || Ok(Box::new(NothingLeft) as _);
                (self.reached.entry(Reachable::Nothing)).or_insert_with(nothing);
                Ok(Reachable::Nothing)
            }
        }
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
        found: Vec::new(),
        absent: Vec::new(),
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
    for (name, sandbox, found) in ended {
        let sandbox = sandbox.as_str().to_owned();
        match found {
            Found::Something(state) => run.found.push((name, sandbox, state)),
            Found::Unsaid => run.ended.push((name, sandbox)),
            Found::Nothing => run.absent.push((name, sandbox)),
        }
    }
    run.sockets = sockets.map(|sockets| sockets.display().to_string());
    run.lost = lost;
    run.failed = unswept.map(failed);
    Ok(run)
}
