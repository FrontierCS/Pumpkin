//! `ls` of a machine whose runs go to a controller: the controller's `serve` answers with its
//! health and the rows of its runs and of its jobs yet to start one, made where the records are,
//! and `ls` adds the rows of the copies of its runs here that it lacks.

use std::time::Duration;

use controller_protocol::link::{
    Health, HealthDisks, HealthDrain, HealthRequest, ListRequest, Listed,
};
use progress::listing::{listed_in, printed_listing, said_beside};
use progress::{Entry, Listing, Unlisted};
use provider::UnixTime;
use schema::words::counted;
use voice::{Exit, next, say};

use super::linking::Build;
use super::{Name, Reached};

// How long a listing may take before `ls` says when it was made: a person reads the rows of a
// listing as they are now.
const STALE: Duration = Duration::from_secs(10);

/// Lists the runs of the controller whose ids start with one of `prefixes`, as `ls` lists those
/// of this machine, and as JSON if `json`.
///
/// With no prefix and not `all`, it leaves out those that ended over a day ago
/// (`progress::listed_since`). It lists the jobs yet to start a run, as `building`, or `unstarted`
/// once they have ended. It adds the copies here of the runs that the controller lacks. Fails,
/// after listing the rest, if a run can't be listed.
pub fn ls(
    client: &config::Client,
    prefixes: &[String],
    all: bool,
    json: bool,
) -> Result<Exit, String> {
    let mut reached = Reached::reach(&client.controller)?;
    let now = progress::now();
    let since = progress::listed_since(prefixes, all, now);
    let Answers {
        health,
        mut listing,
        mut unlisted,
        asked,
    } = answered(&mut reached, prefixes, all)?;
    said_beside(&listing, &unlisted);
    let at = next::At::Controller(reached.name.to_string());
    let runs = super::copies(&reached.name)?;
    let (here, unlisted_here) = listed_in(&runs, false, prefixes, since, now, &at)?;
    said_beside(&here, &unlisted_here);
    // The controller's word on a run wins over a copy's.
    for (id, entry) in here.runs {
        listing.runs.entry(id).or_insert(entry);
    }
    let rows = listing.runs.values().filter_map(Entry::row);
    let jobs = rows.filter(|row| row.live()).count();
    // What it says of itself is no reason to fail the listing.
    say(health.map_or_else(
        |refused| refused,
        |health| said(&reached.name, &health, jobs),
    ));
    unlisted.extend(unlisted_here);
    printed_listing(&listing, &unlisted, &at, since, json)?;
    said_when(asked);
    if !unlisted.is_empty() {
        let runs = counted(unlisted.len(), "run");
        return Err(format!("{runs} can't be listed, as said above"));
    }
    Ok(Exit::Success)
}

/// What the controller's `serve` answers, as [`Reached::asked`] asks it.
fn answered(reached: &mut Reached, prefixes: &[String], all: bool) -> Result<Answers, String> {
    let build = Build::of_this("expected to send it to the controller, to list the runs there")?;
    let (health, listed, asked) =
        reached.asked(&build, "listing the runs", |reached, linked| {
            let health = linked.ask(reached, HealthRequest {})?;
            let asked = progress::now();
            let prefixes = prefixes.to_vec();
            let controller = reached.name.clone();
            let listed = linked.ask(
                reached,
                ListRequest {
                    prefixes,
                    all,
                    controller,
                },
            )?;
            Ok((health, listed, asked))
        })?;
    answers(&reached.name, health, listed, asked)
}

/// What `serve` answered to `Health` and to `List`.
struct Answers {
    /// The controller's health, or why there is none.
    health: Result<Health, String>,
    listing: Listing,
    unlisted: Vec<Unlisted>,
    /// When the listing was asked for, as `serve` makes its rows then.
    asked: UnixTime,
}

fn answers(
    name: &Name,
    health: Result<Health, String>,
    listed: Result<Listed, String>,
    asked: UnixTime,
) -> Result<Answers, String> {
    let Listed { listing, unlisted } =
        listed.map_err(|message| format!("controller `{name}` refused: {message}"))?;
    let health = health
        .map_err(|message| format!("controller `{name}` says nothing of its health: {message}"));
    Ok(Answers {
        health,
        listing,
        unlisted,
        asked,
    })
}

/// What `ls` says of the controller, whose `health` that is, with `jobs` live.
fn said(name: &Name, health: &Health, jobs: usize) -> String {
    let Health {
        up_seconds,
        disks,
        drain,
    } = health;
    let disk = match disks {
        HealthDisks::Shared(disk) => format!("disk {}% used", disk.used_percent()),
        HealthDisks::Split { records, engine } => {
            format!(
                "disk {}% records, {}% engine",
                records.used_percent(),
                engine.used_percent()
            )
        }
    };
    let drain = match drain {
        Some(drain) => match single_line_reason(drain) {
            Some(reason) => format!("; draining: {reason}"),
            None => "; draining".to_owned(),
        },
        None => String::new(),
    };
    format!(
        "controller `{name}`: up {}, {}, {disk}{drain}",
        progress::span(Duration::from_secs(*up_seconds)),
        counted(jobs, "job")
    )
}

fn said_when(began: UnixTime) {
    let took = progress::now().since(began);
    if took < STALE {
        return;
    }
    let began_at = utc(began.since_epoch()).strftime("%H:%M:%S");
    say(format_args!(
        "the runs are listed as they were at {began_at} UTC, {} ago, as \
         the listing took that long to arrive",
        progress::span(took)
    ));
}

/// The time `since_epoch` after the Unix epoch, or the latest time jiff holds if that is past it.
fn utc(since_epoch: Duration) -> jiff::Timestamp {
    let at = jiff::Timestamp::UNIX_EPOCH.saturating_add(since_epoch);
    at.unwrap_or(jiff::Timestamp::MAX)
}

/// Sanitizes an untrusted wire reason into a single non-empty line for terminal output.
fn single_line_reason(drain: &HealthDrain) -> Option<String> {
    let cleaned: String = drain
        .reason
        .as_deref()?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
