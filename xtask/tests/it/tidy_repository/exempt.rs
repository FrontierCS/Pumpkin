//! The code that the checks of Google's Rust guide leave alone until it is rewritten: `pumpkin`,
//! which its split into crates rewrites, and what the I/O redesign rewrites.
//!
//! The list is a ratchet. Each entry names a file, a check, and how many of the check's findings
//! the file holds, and a count the file doesn't hold is a problem, so a fix lowers it. No count
//! may exceed the one in the list where the branch left `origin/main`, for a check that list has,
//! so no entry can be added or raised without failing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::LineColumn;
use syn::{Expr, Item, Lit};

use crate::Result;
use crate::repo::Repo;

const LIST: &str = "xtask/tests/it/tidy_repository/exempt.rs";

/// A check whose findings the list exempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Check {
    /// A `fn new` that returns a `Result`.
    Constructors,
    /// A `let` without a type of what a method with a generic return type gives.
    Inference,
    /// A `for` loop whose header builds a chain of iterator adapters with a closure.
    Loops,
}

impl Check {
    fn findings(self) -> &'static str {
        match self {
            Self::Constructors => "`fn new` returning a `Result`",
            Self::Inference => "`let` without a type",
            Self::Loops => "`for` header with a chain of closures",
        }
    }
}

/// Each exempt file, a check, and how many of the check's findings the file holds.
pub(crate) type List<'a> = &'a [(&'a str, Check, usize)];

pub(super) const EXEMPT: List<'static> = &[
    ("crates/gateway/src/lib.rs", Check::Constructors, 1),
    ("crates/http-client/src/lib.rs", Check::Constructors, 1),
    ("crates/http-client/tests/it/main.rs", Check::Inference, 1),
    ("crates/pumpkin/src/config.rs", Check::Inference, 1),
    ("crates/pumpkin/src/controller/linking.rs", Check::Loops, 1),
    (
        "crates/pumpkin/src/controller/location.rs",
        Check::Constructors,
        1,
    ),
    (
        "crates/pumpkin/src/controller/send/upload.rs",
        Check::Inference,
        1,
    ),
    (
        "crates/pumpkin/src/controller/send/upload.rs",
        Check::Loops,
        1,
    ),
    ("crates/pumpkin/src/host/active.rs", Check::Inference, 1),
    ("crates/pumpkin/src/host/file.rs", Check::Constructors, 1),
    ("crates/pumpkin/src/job/settings.rs", Check::Inference, 1),
    ("crates/pumpkin/src/main.rs", Check::Inference, 1),
    ("crates/pumpkin/src/manifest.rs", Check::Inference, 2),
    ("crates/pumpkin/src/manifest.rs", Check::Loops, 1),
    ("crates/pumpkin/src/star.rs", Check::Inference, 1),
    ("crates/pumpkin/tests/it/controller.rs", Check::Inference, 1),
    ("crates/pumpkin/tests/it/view.rs", Check::Inference, 2),
    ("crates/pumpkin/tests/it/view.rs", Check::Loops, 1),
    ("crates/route/src/read/chat.rs", Check::Inference, 1),
    (
        "crates/route/src/read/generate_content.rs",
        Check::Inference,
        1,
    ),
    ("crates/route/src/read/messages.rs", Check::Inference, 1),
    ("crates/route/tests/it/upstream.rs", Check::Inference, 1),
    ("crates/runtime/src/sandbox.rs", Check::Loops, 1),
    ("crates/sandboxd/src/ctl/call.rs", Check::Inference, 1),
    ("crates/sandboxd/tests/session.rs", Check::Inference, 1),
    ("crates/tls/src/lib.rs", Check::Constructors, 1),
    ("crates/tls/src/lib.rs", Check::Inference, 1),
    ("crates/tls/tests/it.rs", Check::Inference, 1),
];

/// The list, with how many findings of each of its entries the walk found.
pub(super) struct Exempt<'a> {
    list: List<'a>,
    found: BTreeMap<(String, Check), usize>,
}

impl<'a> Exempt<'a> {
    pub(super) fn new(list: List<'a>) -> Self {
        Self {
            list,
            found: BTreeMap::new(),
        }
    }

    /// The `findings` of each check in the file at `path` that the list doesn't exempt: none of a
    /// check whose count the list gives, or all of them if they are more.
    pub(super) fn kept(
        &mut self,
        path: &str,
        findings: Vec<(Check, Vec<(LineColumn, String)>)>,
    ) -> Vec<(LineColumn, String)> {
        let mut kept = Vec::new();
        for (check, sites) in findings {
            let listed = self
                .list
                .iter()
                .find(|entry| entry.0 == path && entry.1 == check);
            if let Some(&(_, _, count)) = listed {
                self.found.insert((path.to_owned(), check), sites.len());
                if sites.len() <= count {
                    continue;
                }
            }
            kept.extend(sites);
        }
        kept
    }

    /// The problems of the list: an entry that isn't a Rust file, a duplicate, and a count that
    /// the file doesn't hold.
    pub(super) fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen = BTreeSet::new();
        for &(path, check, count) in self.list {
            let findings = check.findings();
            if Path::new(path).extension() != Some("rs".as_ref()) {
                problems.push(format!(
                    "{LIST}: `{path}` isn't a Rust file: list each file on its own"
                ));
            } else if !seen.insert((path, check)) {
                problems.push(format!(
                    "{LIST}: duplicate entry for {findings} in `{path}`: keep one"
                ));
            } else {
                let found = self.found.get(&(path.to_owned(), check)).copied();
                problems.extend(miscounted(path, findings, count, found.unwrap_or(0)));
            }
        }
        problems
    }
}

fn miscounted(path: &str, findings: &str, count: usize, found: usize) -> Option<String> {
    let held = format!("{LIST}: `{path}` holds {found} {findings}");
    match found.cmp(&count) {
        Ordering::Equal => None,
        Ordering::Less if found == 0 => Some(format!(
            "{held}, and the list gives {count}: take it off the list"
        )),
        Ordering::Less => Some(format!(
            "{held}, under the {count} the list gives: lower the count to {found}"
        )),
        Ordering::Greater => Some(format!(
            "{held}, over the {count} the list gives, which only goes down: fix the ones it shows"
        )),
    }
}

/// The problems of `list` against the list in the commit where `HEAD` left `origin/main`: each
/// count over that list's for a check that it has. A list that `origin/main` lacks starts here.
pub(crate) fn grown(repo: &Repo<'_>, list: List<'_>) -> Result<Vec<String>> {
    let base = repo.git(["merge-base", "HEAD", "refs/remotes/origin/main"]).map_err(|error| {
        format!(
            "finding where HEAD left origin/main failed, which {LIST} is checked against: fetch \
             origin/main ({error})"
        )
    })?;
    let base = base.trim();
    if repo
        .git(["ls-tree", "--name-only", base, "--", LIST])?
        .trim()
        .is_empty()
    {
        return Ok(Vec::new());
    }
    let (checks, before) = parsed(&repo.git(["show", &format!("{base}:{LIST}")])?)
        .ok_or_else(|| format!("{LIST} at {base} isn't in a form this check reads"))?;
    let mut problems = Vec::new();
    for &(path, check, count) in list {
        let name = format!("{check:?}");
        if !checks.contains(&name) {
            continue;
        }
        let had = before.get(&(path.to_owned(), name)).copied().unwrap_or(0);
        if count > had {
            problems.push(format!(
                "{LIST}: `{path}` is listed with {count} {}, over the {had} that the list held \
                 where HEAD left origin/main: fix them instead, as the list only goes down",
                check.findings()
            ));
        }
    }
    Ok(problems)
}

type Counts = BTreeMap<(String, String), usize>;

/// The names of the `Check` variants that `text`, a version of this file, declares, and the
/// count of each entry of its `EXEMPT`, by file and check.
fn parsed(text: &str) -> Option<(BTreeSet<String>, Counts)> {
    let file = syn::parse_file(text).ok()?;
    let mut checks = BTreeSet::new();
    let mut counts = BTreeMap::new();
    for item in &file.items {
        if let Item::Enum(declared) = item
            && declared.ident == "Check"
        {
            checks.extend(
                declared
                    .variants
                    .iter()
                    .map(|variant| variant.ident.to_string()),
            );
        }
        if let Item::Const(declared) = item
            && declared.ident == "EXEMPT"
        {
            let Expr::Reference(reference) = declared.expr.as_ref() else {
                return None;
            };
            let Expr::Array(entries) = reference.expr.as_ref() else {
                return None;
            };
            for entry in &entries.elems {
                let (path, check, count) = entry_of(entry)?;
                counts.insert((path, check), count);
            }
        }
    }
    Some((checks, counts))
}

fn entry_of(entry: &Expr) -> Option<(String, String, usize)> {
    let Expr::Tuple(tuple) = entry else {
        return None;
    };
    let elements: Vec<&Expr> = tuple.elems.iter().collect();
    let [Expr::Lit(path), Expr::Path(check), Expr::Lit(count)] = elements[..] else {
        return None;
    };
    let (Lit::Str(path), Lit::Int(count)) = (&path.lit, &count.lit) else {
        return None;
    };
    let check = check.path.segments.last()?.ident.to_string();
    Some((path.value(), check, count.base10_parse().ok()?))
}
