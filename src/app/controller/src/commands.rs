use std::time::SystemTime;

use controller_link::stream::Unanswered;
use controller_protocol::link::{
    self, Ask, CancelAnswer, CancelRequest, Job, Jobs, JobsRequest, Owner, ReapRequest,
};
use progress::ending::{Printed, here};
use reap::ReapedRuns;
use retention::KEPT_DAYS;
use stdx::Context as _;
use voice::{Exit, next, say};

use super::follow::{self, Finished};
use super::linking::Build;
use super::send::{send, tree};
use super::{Name, Reached};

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
    say(format_args!(
        "run {} goes to controller `{name}`",
        id.as_str()
    ));
    let mut reached = Reached::reach(client)?;
    let build = send(&mut reached, client, &id, &tree, args)?;
    let id = id.as_str();
    say(format_args!(
        "run {id} is a job on controller `{name}`, which builds it, then runs it"
    ));
    let at = reached.at();
    if wait.is_none() {
        voice::advise("follow it", &next::of_run("wait", &at, id));
    }
    voice::advise("stop it", &next::of_run("cancel", &at, id));
    if let Some(printed) = wait {
        return follow(&mut reached, &build, id, printed);
    }
    voice::print(format!("{id}\n").as_bytes())
        .context(format_args!("run {id} is sent, but printing its id failed"))?;
    Ok(Exit::Success)
}

pub fn wait(client: &config::Client, run: &str, printed: Printed) -> Result<Exit, String> {
    let mut reached = Reached::reach(client)?;
    let (build, id) = job_id(&mut reached, run, Among::Every)?;
    follow(&mut reached, &build, &id, printed)
}

#[derive(Clone, Copy)]
enum Among {
    Every,
    Own,
}

fn job_id(reached: &mut Reached, run: &str, among: Among) -> Result<(Build, String), String> {
    let build = Build::of_this("expected to send it to the controller, to find the run there")?;
    let jobs = reached.asked(&build, "finding the run", |reached, linked| {
        linked.ask(reached, JobsRequest {})
    })?;
    let name = &reached.name;
    let Jobs { member, jobs } =
        jobs.map_err(|message| format!("controller `{name}` refused: {message}"))?;
    let on = format!("on controller `{name}`");
    let whose = |job: &Job| match &job.owner {
        Owner::Member { member: owner } => (*owner != member).then(|| format!("is {owner}'s")),
        Owner::Unread { error } => Some(format!("names a member that can't be read: {error}")),
    };
    let ids = |own: bool| -> Vec<String> {
        let jobs = jobs.iter().filter(|job| !own || whose(job).is_none());
        jobs.map(|job| job.id.clone()).collect()
    };
    let every = ids(false);
    let id = match (runtime::named(&every, run, &on), among) {
        (Ok(id), _) => id,
        (Err(error), Among::Every) => return Err(unnamed(name, &every, run, error)),
        (Err(error), Among::Own) => {
            let own = ids(true);
            let id =
                runtime::named(&own, run, &on).map_err(|_| unnamed(name, &every, run, error))?;
            return Ok((build, id.to_owned()));
        }
    };
    if let Among::Own = among
        && let Some(whose) = jobs.iter().find(|job| job.id == id).and_then(whose)
    {
        let mut flags = reached.at().flags();
        flags.push("--any-member".to_owned());
        let any = next::again("cancel", &flags, &[id.to_owned()]);
        return Err(format!("run {id} {on} {whose}: to stop it: {any}"));
    }
    Ok((build, id.to_owned()))
}

fn unnamed(name: &Name, ids: &[String], run: &str, error: String) -> String {
    let old = retention::jobs::expired(link::started(run), SystemTime::now());
    let none = (ids.iter()).all(|id| runtime::named(std::slice::from_ref(id), run, "").is_err());
    if !old || !none {
        return error;
    }
    let removed = format!(
        "{error}; the controller removes a run's record {KEPT_DAYS} days after its member copied it"
    );
    let copy = super::copies(name).ok().and_then(|runs| {
        let names = runtime::Record::names(&runs).ok()?;
        let id = runtime::named(&names, run, "").ok()?;
        Some(runs.join(id))
    });
    match copy {
        Some(copy) => format!("{removed}: read that copy, here at {}", copy.display()),
        None => format!("{removed}: read that copy"),
    }
}

fn follow(
    reached: &mut Reached,
    build: &Build,
    id: &str,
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
            next::of_run("wait", &reached.at(), id)
        )),
    }
}

fn said_here(
    reached: &mut Reached,
    build: &Build,
    id: &str,
    writer: Option<String>,
    printed: Printed,
) -> Result<Exit, String> {
    let writer = reached.copy(build, id)?.or(writer);
    let name = &reached.name;
    let at = reached.at();
    let dir = super::copies(name)?.join(id);
    if let Some(writer) = writer {
        return Err(format!(
            "copied run {id}'s record to {}; it was made by pumpkin {writer}: read it with that build",
            dir.display()
        ));
    }
    let record = runtime::Record::open(&dir)?;
    let Some(ending) = record.ending()? else {
        return Err(format!(
            "run {id}'s copy, {}, reads as live, though its run has ended: wait for what holds \
             its driver.pid, then follow it again: {}",
            record.dir().display(),
            next::of_run("wait", &at, id)
        ));
    };
    let args = here(&record, reached.config.as_deref(), Some(&name.to_string()))?;
    progress::ending::end(&record, &ending, printed, &at, &args)
}

pub fn cancel(client: &config::Client, run: &str, any_member: bool) -> Result<Exit, String> {
    let mut reached = Reached::reach(client)?;
    let among = if any_member { Among::Every } else { Among::Own };
    let (build, id) = job_id(&mut reached, run, among)?;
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
            let copy = super::copies(name)?.join(&id);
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
