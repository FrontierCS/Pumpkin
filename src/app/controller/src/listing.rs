use std::time::Duration;

use controller_protocol::link::{
    Health, HealthDisks, HealthDrain, HealthRequest, ListRequest, Listed,
};
use progress::listing::{listed_in, printed_listing, said_beside};
use progress::{Entry, Listing, Unlisted};
use provider::UnixTime;
use schema::words::counted;
use voice::{Exit, next, say};

use super::Reached;
use super::linking::{Build, Linked, Unlinked, if_on};

const STALE: Duration = Duration::from_secs(10);

pub fn ls(
    client: &config::Client,
    prefixes: &[String],
    all: bool,
    json: bool,
) -> Result<Exit, String> {
    let reached = Reached::reach(client);
    let name = &reached.name;
    let build = Build::of_this()?;
    let now = progress::now();
    let since = progress::listed_since(prefixes, all, now);
    let answers = if_on(|| answered(&reached, &build, prefixes, all));
    let at = reached.at();
    let runs = super::copies(name)?;
    let (mut listing, mut unlisted) = listed_in(&runs, false, prefixes, since, now, &at)?;
    said_beside(&listing, &unlisted);
    let (exit, asked) = match answers {
        Ok(Answers {
            health,
            listing: there,
            unlisted: unlisted_there,
            asked,
        }) => {
            said_beside(&there, &unlisted_there);
            listing.runs.extend(there.runs);
            unlisted.extend(unlisted_there);
            let rows = listing.runs.values().filter_map(Entry::row);
            let jobs = rows.filter(|row| row.live()).count();
            let named = format!("controller `{name}` in {}", client.path.display());
            say(health.map_or_else(|refused| refused, |health| said(&named, &health, jobs)));
            (Exit::Success, Some(asked))
        }
        Err(Unlinked::Cut(said)) => {
            reached.left_off(&said, "see the others", &next::of_runs("view", &at));
            (Exit::Partial, None)
        }
        Err(Unlinked::Failed(error)) => return Err(error),
    };
    printed_listing(&listing, &unlisted, &at, since, json)?;
    if let Some(asked) = asked {
        said_when(asked);
    }
    if !unlisted.is_empty() {
        let runs = counted(unlisted.len(), "run");
        return Err(format!("{runs} can't be listed, as said above"));
    }
    Ok(exit)
}

struct Answers {
    health: Result<Health, String>,
    listing: Listing,
    unlisted: Vec<Unlisted>,
    asked: UnixTime,
}

fn answered(
    reached: &Reached,
    build: &Build,
    prefixes: &[String],
    all: bool,
) -> Result<Answers, Unlinked> {
    let name = &reached.name;
    let mut linked = Linked::open(reached, build)?;
    let health = linked.ask(reached, HealthRequest {})?;
    let asked = progress::now();
    let request = ListRequest {
        prefixes: prefixes.to_vec(),
        all,
        controller: name.clone(),
        config: reached.config.clone(),
        program: next::program(),
    };
    let Listed { listing, unlisted } = linked
        .ask(reached, request)?
        .map_err(|message| format!("controller `{name}` refused: {message}"))?;
    let health = health
        .map_err(|message| format!("controller `{name}` says nothing of its health: {message}"));
    Ok(Answers {
        health,
        listing,
        unlisted,
        asked,
    })
}

fn said(named: &str, health: &Health, jobs: usize) -> String {
    let Health {
        up_seconds,
        disks,
        failed,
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
    let failing = if failed.is_empty() {
        String::new()
    } else {
        format!(
            "; failing there: {}: its admin finds why with `sudo journalctl --unit=<unit>`",
            failed.join(", ")
        )
    };
    format!(
        "{named}: up {}, {}, {disk}{drain}{failing}",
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

fn utc(since_epoch: Duration) -> jiff::Timestamp {
    let at = jiff::Timestamp::UNIX_EPOCH.saturating_add(since_epoch);
    at.unwrap_or(jiff::Timestamp::MAX)
}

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
