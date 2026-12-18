//! The repository's limit on a source file's lines, with per-file exceptions.
//! A shrinking file must lower its ceiling. A file under the limit needs no exception.

use std::collections::BTreeMap;
use std::path::Path;

use super::SOURCES;
use crate::Result;
use crate::repo::Repo;
use crate::tidy::under_tests;

const TABLE: &str = "xtask/tests/it/tidy_repository/ceilings.rs";

// The ceilings are a ratchet, as TigerBeetle's tidy holds the functions that are already long,
// stops the others growing past its limit, and fails on an exception that names no file:
// https://github.com/tigerbeetle/tigerbeetle/blob/24d92bff033453dcc757adfcd9aa14655d1b1734/src/tidy.zig#L731-L753
// https://github.com/tigerbeetle/tigerbeetle/blob/24d92bff033453dcc757adfcd9aa14655d1b1734/src/tidy.zig#L1496-L1508
/// Each file allowed past [`CAP`], with the most lines it may hold.
pub(crate) type Ceilings<'a> = &'a [(&'a str, usize)];

// A file past the limit holds several things, each better read and changed in a module of its own.
const CAP: usize = 1_000;

const FIX: &str = "put what is new in a module of its own, or split the file into modules that each \
                   hold one thing, in a pull request that only moves code";

pub(super) fn check(
    repo: &Repo<'_>,
    ceilings: Ceilings<'_>,
    paths: &[String],
) -> Result<Vec<String>> {
    Ok(capped(ceilings, line_counts(repo, paths)?))
}

/// The lines of each of `paths` that is a source file ([`SOURCES`]) outside a `tests/` directory.
fn line_counts(repo: &Repo<'_>, paths: &[String]) -> Result<Vec<(String, usize)>> {
    let mut counts = Vec::new();
    for path in paths {
        let file = Path::new(path);
        let extension = file.extension().and_then(|extension| extension.to_str());
        if !under_tests(file) && extension.is_some_and(|extension| SOURCES.contains(&extension)) {
            counts.push((path.clone(), repo.read(path)?.lines().count()));
        }
    }
    Ok(counts)
}

fn capped(exceptions: Ceilings<'_>, counts: Vec<(String, usize)>) -> Vec<String> {
    let mut problems = Vec::new();
    let mut ceilings = BTreeMap::new();
    for &(path, ceiling) in exceptions {
        if ceilings.insert(path, ceiling).is_some() {
            problems.push(format!(
                "{TABLE}: duplicate source file ceiling for `{path}`: keep one entry"
            ));
        }
    }
    for (path, count) in counts {
        let unit = if count == 1 { "line" } else { "lines" };
        let file = format!("{path}: the file has {count} {unit}");
        let ceiling = ceilings.remove(path.as_str());
        let over = count > CAP && count > ceiling.unwrap_or(CAP);
        let problem = match ceiling {
            None if over => format!("{file}, over the cap of {CAP}: {FIX}"),
            Some(ceiling) if over => format!(
                "{file}, over the cap of {CAP} and its ceiling of {ceiling} in {TABLE}, which \
                 only goes down: {FIX}"
            ),
            Some(_) if count <= CAP => {
                format!("{file}, within the cap of {CAP}: take it off {TABLE}")
            }
            Some(ceiling) if count < ceiling => format!(
                "{file}, under its ceiling of {ceiling} in {TABLE}: lower the ceiling to {count}"
            ),
            None | Some(_) => continue,
        };
        problems.push(problem);
    }
    for path in ceilings.keys() {
        problems.push(format!(
            "{TABLE}: `{path}` isn't a source file of the repository: take it off the list"
        ));
    }
    problems
}
