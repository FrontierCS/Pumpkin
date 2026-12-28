use std::collections::BTreeSet;
use std::time::SystemTime;

use controller_link::stream::Unanswered;
use controller_protocol::link::{
    self, Ask, CancelAnswer, CancelRequest, Job, Jobs, JobsRequest, Owner, ReapRequest,
};
use progress::ending::{self, Printed};
use provider::RunTag;
use reap::ReapedRuns;
use retention::KEPT_DAYS;
use runtime::Record;
use stdx::Context as _;
use voice::{Exit, next, say};

use super::follow::{self, Finished};
use super::linking::Build;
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
    let mut reached = Reached::reach(client)?;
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
    There(Box<Reached>, Build, RunTag),
}

/// A prefix must be unique among the controller's runs and this workspace's copies of them, as a
/// copy outlasts a run that the controller prunes.
fn kept(client: &config::Client, run: &str) -> Result<Kept, String> {
    let runs = super::copies(&client.controller.name)?;
    let copied = |id: &str| -> Option<Kept> {
        let record = Record::open(&runs.join(id)).ok()?;
        // Otherwise a reap may since have ended the run, or deleted what it left.
        runtime::left_nothing(record.dir()).then_some(Kept::Copy(record))
    };
    // A full id names one run, so its copy answers without the controller.
    if let Some(copy) = copied(run) {
        return Ok(copy);
    }
    let mut reached = Reached::reach(client)?;
    let (build, Jobs { jobs, .. }) = jobs(&mut reached)?;
    let there: BTreeSet<RunTag> = jobs.into_iter().map(|job| job.id).collect();
    let mut ids = there.clone();
    if runs.try_exists().context(runs.display())? {
        let copied = Record::names(&runs)?.into_iter();
        ids.extend(copied.filter_map(|name| RunTag::try_from(name).ok()));
    }
    let ids: Vec<RunTag> = ids.into_iter().collect();
    let id = named(&ids, run, &reached)?;
    if !there.contains(id) {
        return Ok(Kept::Copy(Record::open(&runs.join(id.as_str()))?));
    }
    if let Some(copy) = copied(id.as_str()) {
        return Ok(copy);
    }
    let id = id.clone();
    Ok(Kept::There(Box::new(reached), build, id))
}

pub fn wait(client: &config::Client, run: &str, printed: Printed) -> Result<Exit, String> {
    match kept(client, run)? {
        Kept::Copy(copy) => ending::follow(&copy, "wait", &super::at(client), printed),
        Kept::There(mut reached, build, id) => follow(&mut reached, &build, &id, printed),
    }
}

pub fn found(client: &config::Client, run: &str) -> Result<(view::Runs, String), String> {
    Ok(match kept(client, run)? {
        Kept::Copy(copy) => {
            let runs = super::copies(&client.controller.name)?;
            let runs = view::Runs::here(runs.display().to_string(), true, super::at(client));
            (runs, copy.id().to_owned())
        }
        Kept::There(reached, build, id) => (viewing::over(*reached, build)?, id.to_string()),
    })
}

fn jobs(reached: &mut Reached) -> Result<(Build, Jobs), String> {
    let build = Build::of_this("expected to send it to the controller, to find the run there")?;
    let jobs = reached.asked(&build, "finding the run", |reached, linked| {
        linked.ask(reached, JobsRequest {})
    })?;
    let jobs =
        jobs.map_err(|message| format!("controller `{}` refused: {message}", reached.name))?;
    Ok((build, jobs))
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
    let mut reached = Reached::reach(client)?;
    let (build, jobs) = jobs(&mut reached)?;
    let id = to_cancel(&reached, &jobs, run, any_member)?;
    let mut body = Vec::new();
    let request = CancelRequest {
        id: id.clone(),
        any_member,
        credential_bytes: link::append_credentials(client.credentials()?, &mut body),
    };
    let name = &client.controller.name;
    let at = reached.at();
    let ask = Ask::Cancel(request);
    let answer = reached.asked(&build, "cancelling the run", |reached, linked| {
        linked.stream(reached, |link| {
            link.send(&ask, &body)?;
            link.read_cancel(|| {
                say(format_args!("stopping run {id}: {}", reap::STOPPING));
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
    if !reached_all {
        voice::advise(
            "remove what it left once its provider can be reached",
            &next::reap(&at),
        );
        return Ok(Exit::Partial);
    }
    Ok(Exit::Success)
}

pub fn reap(client: &config::Client) -> Result<Exit, String> {
    let mut reached = Reached::reach(client)?;
    let at = reached.at();
    let build = Build::of_this("expected to send it to the controller, to reap the runs there")?;
    let mut body = Vec::new();
    let request = Ask::Reap(ReapRequest {
        credential_bytes: link::append_credentials(client.credentials()?, &mut body),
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
