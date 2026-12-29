//! The listing of a runs directory as `ls` makes it, and what `ls` says and prints of one.

use std::path::Path;
use std::{fs, io};

use provider::UnixTime;
use runtime::{Ending, ReadError, Record};
use stdx::Context;
use voice::{advise, next, print, print_painted, say, terminal};

use super::{Entry, Layout, Listed, Listing, Row, Scope, State, Unlisted, lines};

/// Prints `listing` and `unlisted`, the runs it couldn't list, as `ls` does. Its runs that ended
/// before `since` are older. It prints JSON if `json`, else lines laid out for the standard output.
pub fn printed_listing(
    listing: &Listing,
    unlisted: &[Unlisted],
    at: &next::At,
    since: Option<UnixTime>,
    json: bool,
) -> Result<(), String> {
    let lost = (listing.runs.values())
        .filter_map(|entry| entry.row())
        .any(|row| row.state == State::Lost);
    if lost {
        // No reaper runs at a controller's boot, so what a lost run left stays until a reap.
        advise("remove what lost runs left", &next::reap(at));
    }
    let (styled, width) = terminal();
    if json {
        // Indented where the output is styled, for a person, and compact for a program, as gh
        // prints its own:
        // https://github.com/cli/cli/blob/529111a21612ff1e29dc45e567a157df24e0e243/pkg/cmdutil/json_flags.go#L225-L257
        let printed = super::json(listing, unlisted, styled);
        return print(printed.as_bytes()).context("printing the runs failed");
    }
    let scope = match since {
        Some(_) => Scope::Day,
        None => Scope::Every,
    };
    let layout = Layout {
        scope,
        width,
        styled,
    };
    print_painted(&lines(listing, at, &layout)).context("printing the runs failed")
}

/// Says what `ls` says before the table of `listing`, by id: each run that `unlisted` holds, and
/// what of each run's log this `pumpkin` can't read.
pub fn said_beside(listing: &Listing, unlisted: &[Unlisted]) {
    let unread = listing.runs.iter().filter_map(|(id, entry)| {
        let unread = entry.row()?.unread.as_ref()?;
        Some((id, format!("run {id}: {unread}")))
    });
    let unlisted = unlisted.iter().flat_map(|run| {
        let unread =
            (run.unread.as_ref()).map(|unread| (&run.id, format!("run {}: {unread}", run.id)));
        unread.into_iter().chain([(&run.id, run.message.clone())])
    });
    // Stable, so that a run's note comes before why it can't be listed.
    let mut said: Vec<(&String, String)> = unread.chain(unlisted).collect();
    said.sort_by_key(|(id, _)| *id);
    for (_, message) in said {
        say(message);
    }
}

/// The runs of `runs` whose ids start with one of `prefixes`, or every run if there are none, and
/// those that can't be listed.
///
/// A run that ended before `since` is listed as older, and one that another build made and this
/// can't read is an `unread` row. Each row is made at `now`, with its commands naming the runs
/// where `at` says. A `runs` that is missing is an empty listing unless it was `given` by `--runs`.
pub fn listed_in(
    runs: &Path,
    given: bool,
    prefixes: &[String],
    since: Option<UnixTime>,
    now: UnixTime,
    at: &next::At,
) -> Result<(Listing, Vec<Unlisted>), String> {
    let mut listing = Listing::default();
    let mut unlisted = Vec::new();
    if !given && !runs.try_exists().context(runs.display())? {
        return Ok((listing, unlisted));
    }
    for (id, record) in Record::all(runs)? {
        if !prefixed(prefixes, &id) {
            continue;
        }
        // What of its log this `pumpkin` can't read, said even of a run that then can't be listed.
        let mut unread = None;
        let mut left = false;
        let listed = record
            .and_then(|record| {
                if let Some(since) = since
                    && ended(record.dir())?.is_some_and(|ended| ended < since)
                {
                    return Ok(None);
                }
                let ending = record.ending()?;
                let runtime::Readout {
                    mut progress,
                    unread: parts,
                } = record.progress()?;
                if ending.is_none()
                    && let Some(progress) = &mut progress
                {
                    progress.live_at(now);
                }
                unread = super::unread(&parts);
                left = matches!(ending, Some(Ending::Stopped(_)))
                    && !runtime::left_nothing(record.dir());
                let used = record.used()?;
                let listed = Listed::of(&record, record.task()?, ending, progress, used);
                Ok(Some(listed))
            })
            .or_else(|error| {
                let dir = runs.join(&id);
                if let Some(since) = since
                    && ended(&dir)?.is_some_and(|ended| ended < since)
                {
                    return Ok(None);
                }
                Listed::unread(&dir, error).map(Some)
            });
        match listed {
            Ok(Some(listed)) => {
                let mut row = Row::of(&id, &listed, now, at);
                row.unread = unread;
                if left {
                    let reap = next::reap(at);
                    row.note = Some(format!("a sandbox of it may be left: to remove it: {reap}"));
                }
                listing.runs.insert(id, Entry::Row(Box::new(row)));
            }
            Ok(None) => {
                listing.runs.insert(id, Entry::Older);
            }
            Err(message) => unlisted.push(Unlisted {
                id,
                unread,
                message,
            }),
        }
    }
    Ok((listing, unlisted))
}

fn ended(dir: &Path) -> Result<Option<UnixTime>, ReadError> {
    let outcome = dir.join("outcome.json");
    let modified = fs::metadata(&outcome).and_then(|metadata| metadata.modified());
    match modified {
        Ok(modified) => Ok(Some(UnixTime::of(modified).unwrap_or(UnixTime::EPOCH))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ReadError::Failed(format!("{}: {error}", outcome.display()))),
    }
}

/// A job whose run has no record, as `ls` lists it: `building` while its unit is `running`, or
/// `unstarted` once the unit has ended.
pub fn job_listed(running: bool) -> Listed {
    if running {
        Listed::Building
    } else {
        Listed::Unstarted
    }
}

/// Whether `id` starts with one of `prefixes`, or there are none, as [`listed_in`] picks a run.
pub fn picked(prefixes: &[String], id: &str) -> bool {
    prefixed(prefixes, id)
}

fn prefixed(prefixes: &[String], id: &str) -> bool {
    prefixes.is_empty()
        || prefixes
            .iter()
            .any(|prefix| id.starts_with(prefix.as_str()))
}
