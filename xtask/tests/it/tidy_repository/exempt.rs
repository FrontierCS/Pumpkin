//! The code that the checks of Google's Rust guide leave alone until it is rewritten: `pumpkin`,
//! which its split into crates rewrites, and what the I/O redesign rewrites.
//!
//! The list is a ratchet. Each entry names a file, a check, and how many of the check's findings
//! the file holds, and a count the file doesn't hold is a problem, so a fix lowers it. No count
//! may exceed the one in the list where the branch left `origin/main`, for a check that list has,
//! so no entry can be added or raised without failing.
//!
//! The Clippy lints in [`LINTS`] are stricter than the guide. Exempt code expects each on the
//! items it finds, with [`REASON`], and the list counts those expectations.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::LineColumn;
use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{AttrStyle, Attribute, Expr, File, Item, Lit, Meta, Token};

use crate::Result;
use crate::repo::Repo;

const LIST: &str = "xtask/tests/it/tidy_repository/exempt.rs";

/// The reason of each `expect` of one of [`LINTS`] in exempt code.
const REASON: &str = "exempt until its rewrite from a lint stricter than Google's guide, as \
                      xtask/tests/it/tidy_repository/exempt.rs lists";

/// The Clippy lints that exempt code may expect with [`REASON`], each with its check.
const LINTS: [(&str, Check); 2] = [
    ("missing_assert_message", Check::AssertMessages),
    ("wildcard_enum_match_arm", Check::WildcardArms),
];

/// A check whose findings the list exempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Check {
    /// A `fn new` that returns a `Result`.
    Constructors,
    /// A `let` without a type of what a method with a generic return type gives.
    Inference,
    /// A `for` loop whose header builds a chain of iterator adapters with a closure.
    Loops,
    /// An item that expects `clippy::missing_assert_message`.
    AssertMessages,
    /// An item that expects `clippy::wildcard_enum_match_arm`.
    WildcardArms,
}

impl Check {
    fn findings(self) -> &'static str {
        match self {
            Self::Constructors => "`fn new` returning a `Result`",
            Self::Inference => "`let` without a type",
            Self::Loops => "`for` header with a chain of closures",
            Self::AssertMessages => "expectation of `clippy::missing_assert_message`",
            Self::WildcardArms => "expectation of `clippy::wildcard_enum_match_arm`",
        }
    }
}

/// The findings of a check in a file, each with where it is.
pub(super) type Sites = Vec<(LineColumn, String)>;

/// Each exempt file, a check, and how many of the check's findings the file holds.
pub(crate) type List<'a> = &'a [(&'a str, Check, usize)];

pub(super) const EXEMPT: List<'static> = &[
    ("crates/carrier/src/tunnel.rs", Check::WildcardArms, 1),
    ("crates/carrier/src/tunnel/relay.rs", Check::WildcardArms, 1),
    (
        "crates/carrier/src/tunnel/relayed.rs",
        Check::WildcardArms,
        1,
    ),
    ("crates/gateway/src/lib.rs", Check::Constructors, 1),
    ("crates/gateway/tests/it.rs", Check::AssertMessages, 3),
    ("crates/http-client/src/lib.rs", Check::Constructors, 1),
    ("crates/http-client/src/lib.rs", Check::AssertMessages, 2),
    ("crates/http-client/src/lib.rs", Check::WildcardArms, 1),
    ("crates/http-client/tests/it/main.rs", Check::Inference, 1),
    (
        "crates/http-client/tests/it/main.rs",
        Check::AssertMessages,
        2,
    ),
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
    (
        "crates/pumpkin/src/job/settings/envelope.rs",
        Check::AssertMessages,
        1,
    ),
    ("crates/pumpkin/src/link.rs", Check::WildcardArms, 2),
    ("crates/pumpkin/src/link/store.rs", Check::WildcardArms, 1),
    ("crates/pumpkin/src/main.rs", Check::Inference, 1),
    ("crates/pumpkin/src/manifest.rs", Check::Inference, 2),
    ("crates/pumpkin/src/manifest.rs", Check::Loops, 1),
    ("crates/pumpkin/src/serve.rs", Check::WildcardArms, 1),
    ("crates/pumpkin/src/star.rs", Check::Inference, 1),
    ("crates/pumpkin/src/style.rs", Check::WildcardArms, 1),
    ("crates/pumpkin/tests/it/controller.rs", Check::Inference, 1),
    (
        "crates/pumpkin/tests/it/controller.rs",
        Check::AssertMessages,
        4,
    ),
    ("crates/pumpkin/tests/it/help.rs", Check::AssertMessages, 1),
    ("crates/pumpkin/tests/it/view.rs", Check::Inference, 2),
    ("crates/pumpkin/tests/it/view.rs", Check::Loops, 1),
    ("crates/pumpkin/tests/it/view.rs", Check::AssertMessages, 1),
    ("crates/route/src/read.rs", Check::WildcardArms, 1),
    ("crates/route/src/read/chat.rs", Check::Inference, 1),
    (
        "crates/route/src/read/generate_content.rs",
        Check::Inference,
        1,
    ),
    ("crates/route/src/read/messages.rs", Check::Inference, 1),
    ("crates/route/src/read/messages.rs", Check::WildcardArms, 1),
    ("crates/route/src/upstream/read.rs", Check::WildcardArms, 1),
    ("crates/route/tests/it/upstream.rs", Check::Inference, 1),
    (
        "crates/route/tests/it/upstream.rs",
        Check::AssertMessages,
        1,
    ),
    ("crates/route/tests/it/upstream.rs", Check::WildcardArms, 1),
    ("crates/runtime/src/lib.rs", Check::WildcardArms, 1),
    ("crates/runtime/src/sandbox.rs", Check::Loops, 1),
    ("crates/sandboxd/src/ctl/call.rs", Check::Inference, 1),
    ("crates/sandboxd/src/ctl/wait.rs", Check::WildcardArms, 2),
    ("crates/sandboxd/src/model.rs", Check::AssertMessages, 1),
    ("crates/sandboxd/tests/session.rs", Check::Inference, 1),
    ("crates/sandboxd/tests/session.rs", Check::WildcardArms, 1),
    ("crates/tls/src/lib.rs", Check::Constructors, 1),
    ("crates/tls/src/lib.rs", Check::Inference, 1),
    ("crates/tls/src/lib.rs", Check::WildcardArms, 1),
    ("crates/tls/tests/it.rs", Check::Inference, 1),
    ("crates/tls/tests/it.rs", Check::AssertMessages, 3),
    ("crates/tls/tests/it.rs", Check::WildcardArms, 1),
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
        findings: Vec<(Check, Sites)>,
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

/// The `expect`s in `file` that give [`REASON`], each counted for the check of each lint of
/// [`LINTS`] it names, and the problems of the others: one that is inner, and so covers a whole
/// module, and one that names another lint.
pub(super) fn expectations(file: &File) -> (Vec<(Check, Sites)>, Sites) {
    let mut expectations = Expectations::default();
    expectations.visit_file(file);
    let Expectations { counted, problems } = expectations;
    (counted.into_iter().collect(), problems)
}

#[derive(Default)]
struct Expectations {
    counted: BTreeMap<Check, Sites>,
    problems: Sites,
}

impl<'ast> Visit<'ast> for Expectations {
    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        let Some(lints) = exempting(attribute) else {
            return;
        };
        let at = attribute.pound_token.span.start();
        if let AttrStyle::Inner(_) = attribute.style {
            self.problems.push((
                at,
                "an inner `expect` gives the reason of exempt code, which would cover the whole \
                 module: expect the lint on each item that it finds"
                    .to_owned(),
            ));
            return;
        }
        for lint in lints {
            let name = lint.strip_prefix("clippy::").unwrap_or(&lint);
            if let Some(&(_, check)) = LINTS.iter().find(|(listed, _)| *listed == name) {
                let problem = format!(
                    "`{lint}` is expected with the reason of exempt code, but {LIST} lists no \
                     more of them here: fix what it finds in the item"
                );
                self.counted.entry(check).or_default().push((at, problem));
            } else {
                self.problems.push((
                    at,
                    format!(
                        "`{lint}` is expected with the reason of exempt code, which only the \
                         lints that {LIST} counts may give: give the reason that holds"
                    ),
                ));
            }
        }
    }
}

/// The lints that `attribute` expects, if it is an `expect` that gives [`REASON`].
fn exempting(attribute: &Attribute) -> Option<Vec<String>> {
    if !attribute.path().is_ident("expect") {
        return None;
    }
    let arguments = attribute
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    let mut lints = Vec::new();
    let mut exempting = false;
    for argument in &arguments {
        if let Meta::NameValue(pair) = argument
            && pair.path.is_ident("reason")
            && let Expr::Lit(literal) = &pair.value
            && let Lit::Str(text) = &literal.lit
        {
            exempting = text.value() == REASON;
        } else if let Meta::Path(path) = argument {
            let segments: Vec<String> = (path.segments.iter())
                .map(|segment| segment.ident.to_string())
                .collect();
            lints.push(segments.join("::"));
        }
    }
    exempting.then_some(lints)
}
