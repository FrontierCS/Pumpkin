use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use controller_link::stream::Unanswered;
use controller_protocol::link::{
    self, Ask, CancelAnswer, CancelRequest, Job, Jobs, JobsRequest, Owner, ProviderFile,
    ReapRequest,
};
use progress::ending::{self, Printed};
use provider::RunTag;
use reap::ReapedRuns;
use retention::KEPT_DAYS;
use runtime::Record;
use stdx::Context as _;
use voice::{Exit, next, say};

use super::follow::{self, Finished};
use super::linking::{Build, Held, Linked, Unlinked, if_on};
use super::send::{send, tree};
use super::{Reached, viewing};

pub fn run(
    client: &config::Client,
    entry: &task::Entry,
    args: &task::Args,
    wait: Option<Printed>,
) -> Result<Exit, String> {
    let id = runtime::new_id(SystemTime::now())?;
    let name = &client.controller.name;
    let tree = tree(entry, args)?;
    (client.upstreams.models(&tree.workflow)).context(client.path.display())?;
    say(format_args!("run {id} goes to controller `{name}`"));
    let mut reached = Reached::reach(client);
    let build = send(&mut reached, client, &id, &tree, args)?;
    say(format_args!(
        "run {id} is a job on controller `{name}`, which builds it, then runs it"
    ));
    let at = reached.at();
    if wait.is_none() {
        voice::advise("follow it", &next::of_run("wait", &at, id.as_str()));
    }
    voice::advise("stop it", &next::of_run("cancel", &at, id.as_str()));
    if let Some(printed) = wait {
        return follow(&mut reached, &build, &id, printed);
    }
    voice::print(format!("{id}\n").as_bytes())
        .context(format_args!("run {id} is sent, but printing its id failed"))?;
    Ok(Exit::Success)
}

enum Kept {
    Copy(Record),
    There(RunTag),
}

fn copies(runs: &Path) -> Result<Vec<RunTag>, String> {
    if !runs.try_exists().context(runs.display())? {
        return Ok(Vec::new());
    }
    let names = Record::names(runs)?.into_iter();
    Ok(names
        .filter_map(|name| RunTag::try_from(name).ok())
        .collect())
}

fn whole_copy(runs: &Path, id: &str) -> Option<Record> {
    let record = Record::open(&runs.join(id)).ok()?;
    // Otherwise a reap may since have ended the run, or deleted what it left.
    runtime::left_nothing(record.dir()).then_some(record)
}

/// A prefix must be unique among the controller's runs and this workspace's copies of them, as a
/// copy outlasts a run that the controller prunes.
fn kept(reached: &mut Reached, build: &Build, runs: &Path, run: &str) -> Result<Kept, String> {
    let Jobs { jobs, .. } = jobs(reached, build)?;
    let there: BTreeSet<RunTag> = jobs.into_iter().map(|job| job.id).collect();
    let mut ids = there.clone();
    ids.extend(copies(runs)?);
    let ids: Vec<RunTag> = ids.into_iter().collect();
    let id = named(&ids, run, reached)?;
    if !there.contains(id) {
        return Ok(Kept::Copy(Record::open(&runs.join(id.as_str()))?));
    }
    Ok(match whole_copy(runs, id.as_str()) {
        Some(copy) => Kept::Copy(copy),
        None => Kept::There(id.clone()),
    })
}

pub fn wait(client: &config::Client, run: &str, printed: Printed) -> Result<Exit, String> {
    let runs = super::copies(&client.controller.name)?;
    let said = |copy: &Record| ending::follow(copy, "wait", &super::at(client), printed);
    // A full id names one run, so its copy answers without the controller.
    if let Some(copy) = whole_copy(&runs, run) {
        return said(&copy);
    }
    let mut reached = Reached::reach(client);
    let build = Build::of_this()?;
    match kept(&mut reached, &build, &runs, run)? {
        Kept::Copy(copy) => said(&copy),
        Kept::There(id) => follow(&mut reached, &build, &id, printed),
    }
}

pub struct Found {
    pub runs: view::Runs,
    pub id: String,
    pub exit: Exit,
}

pub fn found(client: &config::Client, run: &str) -> Result<Found, String> {
    let runs = super::copies(&client.controller.name)?;
    let here = |id: &str, exit| Found {
        runs: view::Runs::here(runs.display().to_string(), true, super::at(client)),
        id: id.to_owned(),
        exit,
    };
    if whole_copy(&runs, run).is_some() {
        return Ok(here(run, Exit::Success));
    }
    let mut reached = Reached::reach(client);
    let build = Build::of_this()?;
    match if_on(|| Linked::open(&reached, &build)) {
        Ok(linked) => reached.held = Held::Open(linked),
        Err(Unlinked::Failed(error)) => return Err(error),
        Err(Unlinked::Cut(said)) => {
            let wait = next::of_run("wait", &reached.at(), run);
            reached.left_off(&said, "read the run there", &wait);
            let ids = copies(&runs)?;
            let id = runtime::named(&ids, run, "copied here")?;
            return Ok(here(id.as_str(), Exit::Partial));
        }
    }
    Ok(match kept(&mut reached, &build, &runs, run)? {
        Kept::Copy(copy) => here(copy.id(), Exit::Success),
        Kept::There(id) => Found {
            runs: viewing::over(reached, build),
            id: id.to_string(),
            exit: Exit::Success,
        },
    })
}

fn jobs(reached: &mut Reached, build: &Build) -> Result<Jobs, String> {
    let jobs = reached.asked(build, "finding the run", |reached, linked| {
        linked.ask(reached, JobsRequest {})
    })?;
    jobs.map_err(|message| format!("controller `{}` refused: {message}", reached.name))
}

/// The id of the job that `cancel` stops, which `run` names. Without `any_member` it is one of this
/// member's, even if `run` matches other members' jobs too.
fn to_cancel(
    reached: &Reached,
    jobs: &Jobs,
    run: &str,
    any_member: bool,
) -> Result<RunTag, String> {
    let Jobs { member, jobs } = jobs;
    let name = &reached.name;
    let whose = |job: &Job| match &job.owner {
        Owner::Member { member: owner } => (owner != member).then(|| format!("is {owner}'s")),
        Owner::Unread { error } => Some(format!("names a member that can't be read: {error}")),
    };
    let ids = |own: bool| -> Vec<RunTag> {
        let jobs = jobs.iter().filter(|job| !own || whose(job).is_none());
        jobs.map(|job| job.id.clone()).collect()
    };
    let every = ids(false);
    let id = match named(&every, run, reached) {
        Ok(id) => id,
        Err(error) if any_member => return Err(error),
        Err(error) => {
            return named(&ids(true), run, reached).cloned().map_err(|_| error);
        }
    };
    if !any_member && let Some(whose) = jobs.iter().find(|job| job.id == *id).and_then(whose) {
        let mut flags = reached.at().flags();
        flags.push("--any-member".to_owned());
        let any = next::again("cancel", &flags, &[id.to_string()]);
        return Err(format!(
            "run {id} on controller `{name}` {whose}: to stop it: {any}"
        ));
    }
    Ok(id.clone())
}

fn named<'n>(ids: &'n [RunTag], run: &str, reached: &Reached) -> Result<&'n RunTag, String> {
    let on = format!("on controller `{}`", reached.name);
    runtime::named(ids, run, &on).map_err(|error| {
        let old = retention::jobs::expired(link::started(run), SystemTime::now());
        if !old || ids.iter().any(|id| id.as_str().starts_with(run)) {
            return error;
        }
        format!(
            "{error}; the controller removes a run's record {KEPT_DAYS} days after its member \
             copied it: to read that copy, in the workspace that holds it: {}",
            next::of_run("wait", &reached.at(), run)
        )
    })
}

fn follow(
    reached: &mut Reached,
    build: &Build,
    id: &RunTag,
    printed: Printed,
) -> Result<Exit, String> {
    let finished = follow::job(reached, build, id)?;
    let name = &reached.name;
    match finished {
        Finished::Ran { writer } => said_here(reached, build, id, writer, printed),
        Finished::Unstarted => Err(format!(
            "run {id}'s job on controller `{name}` ended before the run started, as its log \
             says above: once that is fixed, run the task again as it was sent; to see that log \
             again: {}",
            next::of_run("wait", &reached.at(), id.as_str())
        )),
    }
}

fn said_here(
    reached: &mut Reached,
    build: &Build,
    id: &RunTag,
    writer: Option<String>,
    printed: Printed,
) -> Result<Exit, String> {
    let writer = reached.copy(build, id)?.or(writer);
    let name = &reached.name;
    let at = reached.at();
    let dir = super::copies(name)?.join(id.as_str());
    if let Some(writer) = writer {
        return Err(format!(
            "copied run {id}'s record to {}; it was made by pumpkin {writer}: read it with that build",
            dir.display()
        ));
    }
    let record = Record::open(&dir)?;
    let Some(ending) = record.ending()? else {
        return Err(format!(
            "run {id}'s copy, {}, reads as live, though its run has ended: wait for what holds \
             its driver.pid, then follow it again: {}",
            record.dir().display(),
            next::of_run("wait", &at, id.as_str())
        ));
    };
    ending::end(&record, &ending, printed, &at)
}

pub fn cancel(client: &config::Client, run: &str, any_member: bool) -> Result<Exit, String> {
    let mut reached = Reached::reach(client);
    let build = Build::of_this()?;
    let jobs = jobs(&mut reached, &build)?;
    let id = to_cancel(&reached, &jobs, run, any_member)?;
    let mut body = Vec::new();
    let request = CancelRequest {
        id: id.clone(),
        any_member,
        files: append_files(client, &mut body),
    };
    let name = &client.controller.name;
    let at = reached.at();
    let ask = Ask::Cancel(request);
    let answer = reached.asked(&build, "cancelling the run", |reached, linked| {
        linked.stream(reached, |link| {
            link.send(&ask, &body)?;
            link.read_cancel(|| {
                say(format_args!("stopping run {id}: {}", reap::STOPPING));
                voice::advise(reap::WAITS, &next::of_run("wait", &at, id.as_str()));
            })
        })
    })??;
    let reaped = match answer {
        CancelAnswer::Unstarted => {
            say(format_args!(
                "run {id}'s job on controller `{name}` is stopped, before the run started"
            ));
            return Ok(Exit::Success);
        }
        CancelAnswer::Stopped { writer } => {
            let writer = reached.copy(&build, &id)?.or(writer);
            let copy = super::copies(name)?.join(id.as_str());
            let writer = writer.map_or_else(
                || "the pumpkin that made it".to_owned(),
                |build| format!("pumpkin {build}"),
            );
            say(format_args!(
                "stopped job {id} on controller `{name}`; copied its record to {}: read it with {writer}",
                copy.display()
            ));
            return Ok(Exit::Success);
        }
        CancelAnswer::Ended { reaped } => reaped.said(&at),
        CancelAnswer::EndedUnreaped { message } => Err(message),
    };
    let reached_all = match reaped {
        Ok(reached_all) => reached_all,
        Err(message) => {
            if let Err(error) = reached.copy(&build, &id) {
                say(error);
            }
            return Err(message);
        }
    };
    said_here(&mut reached, &build, &id, None, Printed::Nothing)?;
    Ok(if reached_all {
        Exit::Success
    } else {
        Exit::Partial
    })
}

/// Appends the files of the client's providers to `body`. One that can't be read is left out, as
/// stopping a run, or reaping another, may do without.
fn append_files(client: &config::Client, body: &mut Vec<u8>) -> Vec<ProviderFile> {
    let mut files = Vec::new();
    for (provider, mut brought) in client.controller.providers.clone() {
        for (setting, path) in brought.files() {
            match fs::read(&*path) {
                Ok(read) => {
                    files.push(ProviderFile {
                        provider: provider.clone(),
                        setting: setting.clone(),
                        bytes: read.len(),
                    });
                    body.extend(read);
                }
                Err(error) => say(format_args!(
                    "{} can't be read ({error}), so what needs it on provider `{provider}` can't be \
                     removed",
                    path.display()
                )),
            }
        }
    }
    files
}

pub fn reap(client: &config::Client) -> Result<Exit, String> {
    let mut reached = Reached::reach(client);
    let at = reached.at();
    let build = Build::of_this()?;
    let mut body = Vec::new();
    let request = Ask::Reap(ReapRequest {
        files: append_files(client, &mut body),
    });
    let reaped = reached.asked(&build, "reaping the runs", |reached, linked| {
        linked.stream(reached, |link| {
            link.send(&request, &body)?;
            let mut reaped = ReapedRuns::default();
            let read = link.read_reap(|reaping| reaped.said(reaping, &at));
            let read = read.inspect_err(|error| {
                if matches!(error, Unanswered::Unreached(_)) {
                    say(
                        "the reap's reply was cut: the output may omit ids of runs already cleaned",
                    );
                }
            })?;
            Ok(read.map(|()| reaped))
        })
    })??;
    Ok(reaped.report(&at))
}
