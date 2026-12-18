//! Tests of xtask's modules, on scratch Git repositories where they use Git, and of the consumer
//! entry `dist/pumpkin`. xtask is a binary, so its test binary compiles their modules itself.

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::error::Error;
use std::fs;
use std::path::Path;

use expect_test::{Expect, expect};
use repo::Repo;
use test_support::TestDir;

mod aws_certificates;
mod doc_examples;
mod entry;
mod live;
#[path = "../../src/repo.rs"]
mod repo;
#[path = "../../src/tidy.rs"]
mod tidy;
mod tidy_repository;
use tidy_repository::limits::Ceilings;
#[path = "../../src/wait.rs"]
mod wait;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// In the repository's one commit.
    Tracked,
    Untracked,
    /// In a directory the repository ignores.
    Ignored,
    /// Tracked, then deleted from the working tree.
    Deleted,
}

/// Writes `files`, each a path, its text and how it stands, into a new Git repository, and runs
/// `run` there; the repository's path shows as `<repo>`. The repository has a tracked
/// [`GUIDE`] unless `files` gives one.
fn check(
    files: &[(&str, String, Standing)],
    run: impl FnOnce(&Repo<'_>) -> String,
    expect: &Expect,
) {
    let scratch = TestDir::new();
    let dir = scratch.path();
    let repo = Repo { root: dir };
    repo.git(["init", "--quiet"]).unwrap();
    write(dir, ".gitignore", "ignored/\n");
    let guide = (GUIDE, "# Architecture\n".to_owned(), Standing::Tracked);
    let given = files.iter().any(|(path, ..)| *path == GUIDE);
    let fallback = [&guide].into_iter().filter(|_| !given);
    for (path, text, standing) in files.iter().chain(fallback) {
        write(dir, path, text);
        if matches!(standing, Standing::Tracked | Standing::Deleted) {
            repo.git(["add", "--", path]).unwrap();
        }
        if *standing == Standing::Deleted {
            fs::remove_file(dir.join(path)).unwrap();
        }
    }
    // An author, as git reads no configuration that names one.
    let author = [
        "-c",
        "user.name=xtask",
        "-c",
        "user.email=xtask@example.com",
    ];
    repo.git(
        author
            .into_iter()
            .chain(["commit", "--quiet", "--allow-empty", "--message", "base"]),
    )
    .unwrap();
    let reported = run(&repo);
    expect.assert_eq(&reported.replace(dir.to_str().unwrap(), "<repo>"));
}

/// The architecture guide, which the repository lint requires.
const GUIDE: &str = "docs/architecture.md";

/// Writes `text` at `path` below `dir`, making its directory if need be.
fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn tidy(repo: &Repo<'_>) -> String {
    tidy_with_ceilings(repo, &[])
}

fn tidy_with_ceilings(repo: &Repo<'_>, ceilings: Ceilings<'_>) -> String {
    match tidy_repository::check(repo, ceilings, &[], &[]) {
        Ok(()) => "passed".to_owned(),
        Err(error) => error.to_string(),
    }
}

fn lines(line: &str, count: usize) -> String {
    format!("{line}\n").repeat(count)
}

#[test]
fn caps() {
    use Standing::{Deleted, Ignored, Tracked, Untracked};
    let at_caps = lines("//! A line.", 25) + &lines("/// A line.", 9) + "fn f() {}\n";
    let behind_attribute = format!(
        "#![expect(\n    dead_code,\n    reason = \"a reason\"\n)]\n{}",
        lines("//! A line.", 26)
    );
    let in_parts = format!(
        "/* A comment. */\n{}\n#![doc = \"A line.\"]\n{}",
        lines("//! A line.", 15),
        lines("//! A line.", 10)
    );
    let item_in_parts = format!(
        "{}#[derive(Debug)]\n\n// A comment.\n{}#[doc = \"A line.\"]\nstruct S;\n",
        lines("/// A line.", 5),
        lines("/// A line.", 4)
    );
    let raw = format!(
        "const S: &str = r#\"\n{}\"#;\nconst B: &[u8] = br\"\n{}\";\nfn f() {{}}\n",
        lines("/// Not a doc.", 20),
        lines("//! Not a doc.", 41)
    );
    let separate =
        lines("/// A line.", 9) + "fn a() {}\n" + &lines("/// A line.", 9) + "fn b() {}\n";
    let long_item = lines("/// A line.", 10) + "fn f() {}\n";
    let method = format!(
        "struct S;\nimpl S {{\n{}    fn f() {{}}\n}}\n",
        lines("    /// A line.", 10)
    );
    let inline_module = format!("mod m {{\n{}}}\n", lines("    //! A line.", 26));
    let macro_rule = format!(
        "macro_rules! m {{\n    () => {{\n{}        fn f() {{}}\n    }};\n}}\n",
        lines("        /// A line.", 10)
    );
    check(
        &[
            ("at_caps.rs", at_caps, Tracked),
            ("behind_attribute.rs", behind_attribute, Tracked),
            ("in_parts.rs", in_parts, Tracked),
            ("item_in_parts.rs", item_in_parts, Tracked),
            ("raw.rs", raw, Tracked),
            ("separate.rs", separate, Tracked),
            ("method.rs", method, Tracked),
            ("inline_module.rs", inline_module, Tracked),
            ("macro_rule.rs", macro_rule, Tracked),
            ("é.rs", long_item.clone(), Tracked),
            ("untracked.rs", long_item.clone(), Untracked),
            ("ignored/long.rs", long_item.clone(), Ignored),
            ("deleted.rs", long_item, Deleted),
        ],
        tidy,
        &expect![[r#"
            untracked.rs:1: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            behind_attribute.rs:5: the module doc is 26 lines, over the cap of 25: shorten it to 25 or fewer, moving each fact to its home
            in_parts.rs:2: the module doc is 26 lines, over the cap of 25: shorten it to 25 or fewer, moving each fact to its home
            inline_module.rs:2: the module doc is 26 lines, over the cap of 25: shorten it to 25 or fewer, moving each fact to its home
            item_in_parts.rs:1: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            macro_rule.rs:3: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            method.rs:3: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            é.rs:1: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home"#]],
    );
}

#[test]
fn forms() {
    use Standing::Tracked;
    let example = format!(
        "/// ```\n/// let s = r#\"\n{}/// \"#;\n/// ```\nfn f() {{}}\n",
        lines("/// A line.", 6)
    );
    let strings = format!(
        "const A: &str = \"-r\";\nconst B: &str = \"r#\";\nconst C: &CStr = cr\"\n{}\";\n\
         const D: &str = \"\n{}\";\n{}fn f() {{}}\n",
        lines("/// Not a doc.", 16),
        lines("//! Not a doc.", 41),
        lines("/// A line.", 10)
    );
    let bracket = format!(
        "#[expect(\n    dead_code,\n    reason = \"a [bracket\"\n)]\nfn a() {{}}\n{}fn b() {{}}\n",
        lines("/// A line.", 10)
    );
    let blocks = format!(
        "/*!\n{}*/\n/**\n{}*/\nfn f() {{}}\n",
        lines(" A line.", 24),
        lines(" A line.", 8)
    );
    let attributes = format!(
        "#[doc = \"A line.\n{}\"]\nfn f() {{}}\n{}#[doc(hidden)]\nfn g() {{}}\n",
        lines("A line.", 8),
        lines("/// A line.", 9)
    );
    let invalid = "fn f() {\n    let c = 'ab';\n}\n".to_owned();
    check(
        &[
            ("example.rs", example, Tracked),
            ("strings.rs", strings, Tracked),
            ("bracket.rs", bracket, Tracked),
            ("blocks.rs", blocks, Tracked),
            ("attributes.rs", attributes, Tracked),
            ("invalid.rs", invalid, Tracked),
        ],
        tidy,
        &expect![[r#"
            attributes.rs:1: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            blocks.rs:1: the module doc is 26 lines, over the cap of 25: shorten it to 25 or fewer, moving each fact to its home
            blocks.rs:27: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            bracket.rs:6: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            example.rs:1: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            invalid.rs:2:13: the file is not valid Rust here, so it can't be checked: make it valid Rust
            strings.rs:64: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home"#]],
    );
}

#[test]
fn unreachable() {
    use Standing::Tracked;
    let bare = format!(
        "fn f() {{\n    unreachable!()\n}}\n{}fn g() {{\n    std::unreachable![];\n}}\n\
         macro_rules! m {{\n    () => {{ core::unreachable! {{}} }};\n}}\n\
         fn h(x: u8) {{\n    debug_assert!(x > 0);\n    std::debug_assert_eq!(x, 1, \"why\");\n    \
         debug_assert_ne![x, 2];\n}}\n",
        lines("/// A line.", 10)
    );
    let messages = "#![expect(unreachable_pub, reason = \"unreachable!()\")]\n\
                    fn f(x: u8) {\n    unreachable!(\"x is {x}\");\n    unreachable!(\"why\", );\n\
                    // unreachable!()\n    let _ = \"unreachable!()\";\n    unreachable(());\n}\n\
                    fn h(x: u8) {\n    assert!(x > 0);\n    assert_eq!(x, 1);\n    \
                    // debug_assert!(x)\n    let _ = \"debug_assert!(x)\";\n    debug_assert(x);\n}\n"
        .to_owned();
    check(
        &[
            ("bare.rs", bare, Tracked),
            ("messages.rs", messages, Tracked),
        ],
        tidy,
        &expect![[r#"
            bare.rs:2:5: `unreachable!` has no message: say in one why only a bug can reach it
            bare.rs:4: an item's doc is 10 lines, over the cap of 9: shorten it to 9 or fewer, moving each fact to its home
            bare.rs:15:10: `unreachable!` has no message: say in one why only a bug can reach it
            bare.rs:18:19: `unreachable!` has no message: say in one why only a bug can reach it
            bare.rs:21:5: `debug_assert!` is skipped by release builds: use `assert!`, which guards the real run too
            bare.rs:22:10: `debug_assert_eq!` is skipped by release builds: use `assert_eq!`, which guards the real run too
            bare.rs:23:5: `debug_assert_ne!` is skipped by release builds: use `assert_ne!`, which guards the real run too"#]],
    );
}

#[test]
fn formatting() {
    use Standing::Tracked;
    let invisible = "const JOINED: &str = \"a\u{200d}b\";\nconst RAW: &str = r\"\u{feff}\";\n\
                     const ESCAPED: &str = \"a\\u{200d}b\";\nconst C: char = '\u{fe0f}';\n\
                     /// A doc with a \u{200b} in it.\nfn f() {}\n// A comment with a \u{2060}.\n"
        .to_owned();
    let skipped = "#[rustfmt::skip]\nconst A: [u8; 2] = [1,  2];\n\
                   // Aligned by hand, as a table.\n#[rustfmt::skip]\nconst B: [u8; 2] = [1,  2];\n\
                   #[cfg_attr(rustfmt, rustfmt::skip)]\nfn g() {}\n\
                   /// A doc.\n#[rustfmt::skip::macros(vec)]\nfn h() {}\n\
                   mod m {\n    #![rustfmt::skip]\n}\n#[rustfmt_skip]\nfn i() {}\n\
                   #[expect(dead_code, reason = \"rustfmt::skip\")]\nfn j() {}\n\
                   // Aligned by hand, as a table.\n#[expect(\n    dead_code,\n    \
                   reason = \"a reason\"\n)]\n#[rustfmt::skip]\nconst C: [u8; 2] = [1,  2];\n\
                   /// A doc.\n// Aligned by hand, as a table.\n#[rustfmt::skip]\n\
                   const D: [u8; 2] = [1,  2];\n\
                   // SAFETY: nothing here is unsafe.\n#[rustfmt::skip]\nconst E: [u8; 2] = [1,  2];\n\
                   //\n#[rustfmt::skip]\nconst F: [u8; 2] = [1,  2];\n\
                   // Generated from the table above.\n#[rustfmt::skip::macros(vec)]\nfn k() {}\n"
        .to_owned();
    check(
        &[
            ("invisible.rs", invisible, Tracked),
            ("skipped.rs", skipped, Tracked),
        ],
        tidy,
        &expect![[r#"
            invisible.rs:1:24: a literal holds U+200D, which shows as nothing: write it as the escape `\u{200d}`, in a literal that isn't raw
            invisible.rs:2:21: a literal holds U+FEFF, which shows as nothing: write it as the escape `\u{feff}`, in a literal that isn't raw
            invisible.rs:4:18: a literal holds U+FE0F, which shows as nothing: write it as the escape `\u{fe0f}`, in a literal that isn't raw
            skipped.rs:1:1: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment
            skipped.rs:6:1: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment
            skipped.rs:9:1: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment
            skipped.rs:12:5: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment
            skipped.rs:14:1: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment
            skipped.rs:30:1: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment
            skipped.rs:33:1: `#[rustfmt::skip]` has no `//` comment above its attributes that says why: let rustfmt format the code, or skip it only to align a table by hand or for generated code, and say which in that comment"#]],
    );
}

#[test]
fn constructors() {
    use Standing::Tracked;
    let constructors = "struct S;\nimpl S {\n    fn new() -> Result<Self, String> {}\n    \
                        pub fn new() -> io::Result<Self> {}\n    \
                        fn new() -> std::result::Result<Self, E> {}\n    \
                        fn try_new() -> Result<Self, String> {}\n    fn new() -> Self {}\n    \
                        fn new() -> Option<Self> {}\n    fn new(&self) -> Result<(), E> {}\n}\n\
                        impl Make for S {\n    fn new() -> Result<Self, String> {}\n}\n\
                        fn new() -> Result<S, String> {}\n\
                        fn f() {\n    impl S {\n        fn new() -> Result<Self, E> {}\n    }\n}\n"
        .to_owned();
    check(
        &[("constructors.rs", constructors, Tracked)],
        tidy,
        &expect![[r#"
            constructors.rs:3:8: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail
            constructors.rs:4:12: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail
            constructors.rs:5:8: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail
            constructors.rs:17:12: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail"#]],
    );
}

#[test]
fn inference() {
    use Standing::Tracked;
    let lets = "fn f() {\n    let a = it.collect();\n    let b: Vec<_> = it.collect();\n    \
                let c = it.collect::<Vec<_>>();\n    let d = s.parse::<u32>()?;\n    \
                let mut e = (s.parse().unwrap());\n    let g = s.parse().map_err(f)?.into();\n    \
                let (h, i) = pair.into();\n    let Point { x, y } = s.parse()?;\n    \
                let Ok(j) = s.parse::<u32>() else { return };\n    let _ = s.parse::<u32>();\n    \
                let k = x.to_string();\n    let l = it.collect::<Vec<_>>().len();\n    \
                let m = xs.iter().sum::<u64>();\n    let n = || {\n        let o = z.into();\n        \
                o\n    };\n    let r = s.collect(path);\n    let t = s.into(1).unwrap();\n}\n"
        .to_owned();
    check(
        &[("lets.rs", lets, Tracked)],
        tidy,
        &expect![[r#"
            lets.rs:2:5: a `let` holds what `.collect()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:4:5: a `let` holds what `.collect()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:5:5: a `let` holds what `.parse()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:6:5: a `let` holds what `.parse()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:7:5: a `let` holds what `.into()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:8:5: a `let` holds what `.into()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:14:5: a `let` holds what `.sum()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer
            lets.rs:16:9: a `let` holds what `.into()` returns, with no type: write the type on the `let`, and leave in a turbofish only what the compiler can't infer"#]],
    );
}

#[test]
fn loops() {
    use Standing::Tracked;
    let loops = "fn f() {\n    for x in v.iter().filter(|x| x.ok) {}\n    for x in v.iter().map(g) {}\n    \
                 for x in v.iter().zip(w.iter().map(|w| w.0)) {}\n    \
                 for e in [c.remove(\"box\", |_| None)] {}\n    \
                 for x in cache.get_or_insert_with(k, || v) {}\n    \
                 for x in &mut (v.iter_mut()).filter(|x| x.ok) {}\n    \
                 let xs = v.iter().filter(|x| x.ok);\n    for x in xs {}\n    \
                 for part in text.split(|c| c == ',') {\n        \
                 for y in part.chars().take_while(|c| c.is_ascii()) {}\n    }\n    \
                 for x in option.map(|o| o.0) {}\n    for x in thing.split().map(|p| p.0) {}\n    \
                 for i in (0..n).filter(|i| i % 2 == 0) {}\n}\n"
        .to_owned();
    check(
        &[("loops.rs", loops, Tracked)],
        tidy,
        &expect![[r#"
            loops.rs:2:5: a `for` loop's header builds a chain with a closure: name the chain in a `let` before the loop, and loop over that
            loops.rs:4:5: a `for` loop's header builds a chain with a closure: name the chain in a `let` before the loop, and loop over that
            loops.rs:7:5: a `for` loop's header builds a chain with a closure: name the chain in a `let` before the loop, and loop over that
            loops.rs:11:9: a `for` loop's header builds a chain with a closure: name the chain in a `let` before the loop, and loop over that
            loops.rs:15:5: a `for` loop's header builds a chain with a closure: name the chain in a `let` before the loop, and loop over that"#]],
    );
}

#[test]
fn exempt() {
    use Standing::Tracked;
    use tidy_repository::exempt::Check::{AssertMessages, Constructors};
    let found =
        |count| "struct S;\nimpl S {\n    fn new() -> Result<Self, String> {}\n}\n".repeat(count);
    let reason = "reason = \"exempt until its rewrite from a lint stricter than Google's guide, as \
                  xtask/tests/it/tidy_repository/exempt.rs lists\"";
    let expected = |inner, lint| format!("#{inner}[expect({lint}, {reason})]\nfn f() {{}}\n");
    check(
        &[
            ("src/held.rs", found(2), Tracked),
            ("src/grown.rs", found(2), Tracked),
            ("src/shrunk.rs", found(1), Tracked),
            ("src/fixed.rs", "fn f() {}\n".to_owned(), Tracked),
            ("src/new.rs", found(1), Tracked),
            (
                "src/lint.rs",
                expected("", "clippy::missing_assert_message"),
                Tracked,
            ),
            (
                "src/unlisted.rs",
                expected("", "clippy::missing_assert_message"),
                Tracked,
            ),
            (
                "src/inner.rs",
                expected("!", "clippy::missing_assert_message"),
                Tracked,
            ),
            ("src/other.rs", expected("", "clippy::unwrap_used"), Tracked),
        ],
        |repo| {
            let exempt = [
                ("src/held.rs", Constructors, 2),
                ("src/grown.rs", Constructors, 1),
                ("src/shrunk.rs", Constructors, 2),
                ("src/fixed.rs", Constructors, 1),
                ("src/gone.rs", Constructors, 1),
                ("src/", Constructors, 1),
                ("src/held.rs", Constructors, 2),
                ("src/lint.rs", AssertMessages, 1),
            ];
            crate::tidy_repository::check(repo, &[], &[], &exempt)
                .unwrap_err()
                .to_string()
        },
        &expect![[r#"
            src/grown.rs:3:8: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail
            src/grown.rs:7:8: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail
            src/inner.rs:1:1: an inner `expect` gives the reason of exempt code, which would cover the whole module: expect the lint on each item that it finds
            src/new.rs:3:8: `fn new` returns a `Result`: name it `try_new`, which tells a caller that the constructor can fail
            src/other.rs:1:1: `clippy::unwrap_used` is expected with the reason of exempt code, which only the lints that xtask/tests/it/tidy_repository/exempt.rs counts may give: give the reason that holds
            src/unlisted.rs:1:1: `clippy::missing_assert_message` is expected with the reason of exempt code, but xtask/tests/it/tidy_repository/exempt.rs lists no more of them here: fix what it finds in the item
            xtask/tests/it/tidy_repository/exempt.rs: `src/grown.rs` holds 2 `fn new` returning a `Result`, over the 1 the list gives, which only goes down: fix the ones it shows
            xtask/tests/it/tidy_repository/exempt.rs: `src/shrunk.rs` holds 1 `fn new` returning a `Result`, under the 2 the list gives: lower the count to 1
            xtask/tests/it/tidy_repository/exempt.rs: `src/fixed.rs` holds 0 `fn new` returning a `Result`, and the list gives 1: take it off the list
            xtask/tests/it/tidy_repository/exempt.rs: `src/gone.rs` holds 0 `fn new` returning a `Result`, and the list gives 1: take it off the list
            xtask/tests/it/tidy_repository/exempt.rs: `src/` isn't a Rust file: list each file on its own
            xtask/tests/it/tidy_repository/exempt.rs: duplicate entry for `fn new` returning a `Result` in `src/held.rs`: keep one"#]],
    );
}

#[test]
fn exempt_grown() {
    use Standing::Tracked;
    use tidy_repository::exempt::Check::{Constructors, Inference};
    use tidy_repository::exempt::grown;
    let base = "pub(crate) enum Check {\n    Constructors,\n}\n\
                pub(crate) const EXEMPT: &[(&str, Check, usize)] = \
                &[(\"src/a.rs\", Check::Constructors, 2)];\n"
        .to_owned();
    // The list at origin/main has no `Inference`, a check that starts its own list.
    let list = [
        ("src/a.rs", Constructors, 3),
        ("src/b.rs", Constructors, 1),
        ("src/a.rs", Inference, 4),
    ];
    check(
        &[("xtask/tests/it/tidy_repository/exempt.rs", base, Tracked)],
        |repo| {
            let unfetched = grown(repo, &list).unwrap_err().to_string();
            repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"])
                .unwrap();
            let within = grown(repo, &[("src/a.rs", Constructors, 2)]).unwrap();
            let over = grown(repo, &list).unwrap();
            format!("{unfetched}\n{within:?}\n{}", over.join("\n"))
        },
        &expect![[r#"
            finding where HEAD left origin/main failed, which xtask/tests/it/tidy_repository/exempt.rs is checked against: fetch origin/main (`git merge-base HEAD` failed with exit status: 128: fatal: Not a valid object name refs/remotes/origin/main: fix what it reports)
            []
            xtask/tests/it/tidy_repository/exempt.rs: `src/a.rs` is listed with 3 `fn new` returning a `Result`, over the 2 that the list held where HEAD left origin/main: fix them instead, as the list only goes down
            xtask/tests/it/tidy_repository/exempt.rs: `src/b.rs` is listed with 1 `fn new` returning a `Result`, over the 0 that the list held where HEAD left origin/main: fix them instead, as the list only goes down"#]],
    );
    check(
        &[],
        |repo| {
            repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"])
                .unwrap();
            format!("{:?}", grown(repo, &list).unwrap())
        },
        &expect!["[]"],
    );
}

#[test]
fn test_docs() {
    use Standing::Tracked;
    let tests = "/// A doc.\n#[test]\nfn before() {}\n\
                 #[test]\n/// A doc.\n#[ignore = \"a reason\"]\nfn between() {}\n\
                 mod m {\n    #[test]\n    /** A doc. */\n    fn inner() {}\n}\n\
                 #[doc = \"A doc.\"]\n#[test]\nfn attribute() {}\n\
                 #[test]\n// A comment.\nfn commented() {}\n\
                 /// A doc.\nfn helper() {}\n\
                 /// A doc.\n#[cfg(test)]\nfn configured() {}\n\
                 // One.\n// Two.\n#[test]\nfn two_above() {}\n\
                 // One.\n// Two.\n// Three.\n#[test]\nfn three_above() {}\n\
                 #[test]\n    // One.\n    // Two.\n// Three.\n\
                 #[ignore = \"a reason\"]\nfn three_among() {}\n\
                 // One.\n// Two.\n#[test]\n// Three.\nfn split() {}\n\
                 // One.\n// Two.\n// Three.\n\n#[test]\nfn apart() {}\n\
                 // One.\n// Two.\n// Three.\nfn helper_three() {}\n"
        .to_owned();
    check(
        &[("tests.rs", tests, Tracked)],
        tidy,
        &expect![[r#"
            tests.rs:1:1: a test has a doc: remove it, and put a why the test needs in a `//` comment at the line it explains
            tests.rs:5:1: a test has a doc: remove it, and put a why the test needs in a `//` comment at the line it explains
            tests.rs:10:5: a test has a doc: remove it, and put a why the test needs in a `//` comment at the line it explains
            tests.rs:13:1: a test has a doc: remove it, and put a why the test needs in a `//` comment at the line it explains
            tests.rs:28:1: a test has a `//` block of 3 lines, over the cap of 2: keep to a why of a line or two, at the line it explains
            tests.rs:34:5: a test has a `//` block of 3 lines, over the cap of 2: keep to a why of a line or two, at the line it explains"#]],
    );
}

#[test]
fn comments() {
    use Standing::Tracked;
    let markers = "//! A TODO.\n/// A FIXME, then an XXX.\nfn f() {\n    // TODO: one.\n    \
                   let _ = 1; /* a FIXME */\n}\n/** XXX */\n/* Nested /* TODO */ */\nfn g() {}\n\
                   // TODOS, XXXX, FIXME_ONE, A_TODO and todo are words of their own.\n"
        .to_owned();
    let code = "fn f(v: &[u8]) -> Option<u8> {\n    // f(v);\n    // let x = 1;\n    \
                // if v.is_empty() {\n    // }\n    // v[0];\n    //// f(v)?;\n    \
                // A clause;\n    // a `v[0]` and its end;\n    Some(v[0])\n}\n\
                // At the end, with no newline: f(v);"
        .to_owned();
    // `columns` columns: `start`, then words.
    let wide = |start: &str, columns: usize| {
        let words = "ab ".repeat(columns);
        format!("{start}{}x\n", &words[..columns - start.len() - 1])
    };
    let widths = [
        wide("// ", 100),
        wide("// ", 101),
        wide("    /// ", 101),
        wide("//! ", 120),
        wide("let _ = 1; // ", 101),
        "/* A block,\n".to_owned() + &wide(" * ", 101) + " */\n",
        format!("// | {} |\n", "a | ".repeat(30)),
        format!("// https://example.com/{}\n", "a".repeat(100)),
        format!("const S: &str = \"\n{}\";\n", wide("// ", 101)),
        "fn f() {}\n".to_owned(),
    ]
    .concat();
    let literals = "/// ```\n/// f(v);\n/// ```\n#[doc = \"A TODO.\"]\n\
                    fn f() {\n    /* f(v); */\n    let _ = \"// TODO: f(v);\";\n    \
                    let _ = r#\"\n// let x = 1;\n\"#;\n    let _ = '/';\n    let _ = 1 / 2;\n}\n"
        .to_owned();
    check(
        &[
            ("markers.rs", markers, Tracked),
            ("code.rs", code, Tracked),
            ("literals.rs", literals, Tracked),
            ("widths.rs", widths, Tracked),
        ],
        tidy,
        &expect![[r#"
            code.rs:2:5: a `//` comment holds code: remove it, as Git keeps what was there
            code.rs:3:5: a `//` comment holds code: remove it, as Git keeps what was there
            code.rs:4:5: a `//` comment holds code: remove it, as Git keeps what was there
            code.rs:5:5: a `//` comment holds code: remove it, as Git keeps what was there
            code.rs:6:5: a `//` comment holds code: remove it, as Git keeps what was there
            code.rs:7:5: a `//` comment holds code: remove it, as Git keeps what was there
            code.rs:12:1: a `//` comment holds code: remove it, as Git keeps what was there
            markers.rs:1:7: a comment holds `TODO`: open an issue for the work left, and say a known limit as a why at its code
            markers.rs:2:7: a comment holds `FIXME`: open an issue for the work left, and say a known limit as a why at its code
            markers.rs:2:22: a comment holds `XXX`: open an issue for the work left, and say a known limit as a why at its code
            markers.rs:4:8: a comment holds `TODO`: open an issue for the work left, and say a known limit as a why at its code
            markers.rs:5:21: a comment holds `FIXME`: open an issue for the work left, and say a known limit as a why at its code
            markers.rs:7:5: a comment holds `XXX`: open an issue for the work left, and say a known limit as a why at its code
            markers.rs:8:14: a comment holds `TODO`: open an issue for the work left, and say a known limit as a why at its code
            widths.rs:2:101: a line of a comment is 101 columns, over the cap of 100: wrap it
            widths.rs:3:101: a line of a comment is 101 columns, over the cap of 100: wrap it
            widths.rs:4:101: a line of a comment is 120 columns, over the cap of 100: wrap it
            widths.rs:4:1: the file is not valid Rust here, so it can't be checked: make it valid Rust
            widths.rs:5:101: a line of a comment is 101 columns, over the cap of 100: wrap it
            widths.rs:7:101: a line of a comment is 101 columns, over the cap of 100: wrap it"#]],
    );
}

#[test]
fn restated() {
    use Standing::Tracked;
    let docs = "/// A lease.\nstruct LeaseId;\n\
                /// A lease's id, which it keeps once closed.\nstruct LeaseKey;\n\
                /// The SHA-256 digest of `bytes`.\nfn digest(bytes: &[u8]) -> Sha256Digest {}\n\
                /// `/`.\nfn root() {}\n\
                /// ```\n/// A lease.\n/// ```\nstruct Lease;\n\
                /// A [lease](https://example.com/lease-id).\n#[derive(Debug)]\n\
                pub const fn lease_id() {}\n\
                struct S {\n    /// When it was opened.\n    pub(crate) opened: u64,\n    \
                /// When it closes, which no lease outlives.\n    closes: u64,\n}\n\
                enum E {\n    /// At this deadline.\n    Until(Deadline),\n}\n\
                #[doc = \"A lease.\"]\nstruct LeaseRow;\n"
        .to_owned();
    check(
        &[("docs.rs", docs, Tracked)],
        tidy,
        &expect![[r#"
            docs.rs:1:1: the doc's first sentence only restates `LeaseId`, its type or its parameters: say what they leave a caller room to get wrong, or remove the doc
            docs.rs:5:1: the doc's first sentence only restates `digest`, its type or its parameters: say what they leave a caller room to get wrong, or remove the doc
            docs.rs:13:1: the doc's first sentence only restates `lease_id`, its type or its parameters: say what they leave a caller room to get wrong, or remove the doc
            docs.rs:17:5: the doc's first sentence only restates `opened`, its type or its parameters: say what they leave a caller room to get wrong, or remove the doc
            docs.rs:23:5: the doc's first sentence only restates `Until`, its type or its parameters: say what they leave a caller room to get wrong, or remove the doc"#]],
    );
}

#[test]
fn architecture() {
    use Standing::Tracked;
    let map = "# Architecture\n\nThe rules are in [`AGENTS.md`](../AGENTS.md), as in\n\
               [rust-analyzer's](https://github.com/rust-lang/rust-analyzer), under\n\
               [Crates](#crates) and [`style`](dev/style.md#errors).\n\
               [`main.rs`](../src/main.rs) in [`src`](../src/), `[not](../src/)`.\n\
               ![The crates.](figures/crates.svg)\n\n## Crates\n"
        .to_owned();
    let figure = "<svg><title>Crates</title><desc>The crates.</desc></svg>\n".to_owned();
    check(
        &[
            ("docs/architecture.md", map, Tracked),
            ("docs/figures/crates.svg", figure, Tracked),
            ("AGENTS.md", "# Agents\n".to_owned(), Tracked),
            (
                "docs/dev/style.md",
                "# Style\n\n## Errors\n".to_owned(),
                Tracked,
            ),
            ("src/main.rs", "fn main() {}\n".to_owned(), Tracked),
        ],
        tidy,
        &expect![[r#"
            docs/architecture.md:6:13: a link to `../src/main.rs`, code in the repository: name it instead, in backticks
            docs/architecture.md:6:40: a link to `../src/`, code in the repository: name it instead, in backticks"#]],
    );
}

#[test]
fn relative_links() {
    use Standing::{Deleted, Tracked, Untracked};
    let guide = "# Guide\n\n## Setup\n\n## Setup\n\n\
                 ## `cargo xtask ci`, with [a link](other.md) & more! ##\n\n\
                 ## _Emphasis_, __init__ and snake_case\n\n\
                 ## <img alt=\"A logo.\" src=\"figures/logo.svg\"> Logo\n\n\
                 Setext heading\n--------------\n\n\
                 [Good](other.md), [good anchor](other.md#part-two), [own](#setup-1),\n\
                 [code](#cargo-xtask-ci-with-a-link--more), [logo](#-logo).\n\
                 [Emphasis](#emphasis-init-and-snake_case) and [setext](#setext-heading).\n\
                 [Directory](../src/), [root](..), [line](../src/main.rs#L1), [query](other.md?plain=1).\n\
                 [Missing file](gone.md) and [missing anchor](other.md#gone), [third](#setup-2).\n\
                 [Out](../../outside.md) and [absolute](/docs/other.md), ![Image](figures/gone.svg).\n\
                 [Untracked](notes.md), [deleted](deleted.md), [case](#Setup).\n\
                 `[in code](gone.md)` and [external](https://example.com/gone.md), [mail](mailto:a@b).\n\
                 [A [nested](other.md#gone) link](other.md).\n\n\
                 [ref]: gone-ref.md\n[^note]: A footnote, not a link to gone.md.\n\n\
                 ````markdown\n[In a fence](gone.md)\n```\n## Fenced heading\n```\n````\n\n\
                 [Fenced heading](#fenced-heading)\n\n\
                 <!-- [Commented](gone.md) --> and [after a comment](gone-after.md).\n\
                 <!--\n[In a comment block](gone.md)\n\n[Still in it](gone.md)\n-->\n\n\
                 \x20   [Indented code](gone.md)\n\n- An item\n\n    [In the item](gone-item.md)\n\n\
                 <!-- include: src/main.rs -->\n\n[Between markers](gone-between.md)\n\n\
                 <!-- endinclude -->\n\n\
                 [Spaced](my%20file.md), [spaced gone](gone%20file.md), [accented](other.md#caf%C3%A9),\n\
                 [circled](other.md#step--of-two), [pinned](other.md#pinned), [named](other.md#old-name).\n"
        .to_owned();
    let logo = "<svg><title>A logo</title><desc>A logo.</desc></svg>\n".to_owned();
    check(
        &[
            ("docs/guide.md", guide, Tracked),
            (
                "docs/other.md",
                "# Other\n\n## Part two\n\n## Café\n\n## Step ① of two\n\n\
                 <a id=\"pinned\"></a>\n<a name=\"old-name\"></a>\n"
                    .to_owned(),
                Tracked,
            ),
            ("docs/my file.md", "# Mine\n".to_owned(), Tracked),
            ("docs/notes.md", "# Notes\n".to_owned(), Untracked),
            ("docs/deleted.md", "# Deleted\n".to_owned(), Deleted),
            ("docs/figures/logo.svg", logo, Tracked),
            ("src/main.rs", "fn main() {}\n".to_owned(), Tracked),
            ("docs/architecture.md", String::new(), Deleted),
        ],
        tidy,
        &expect![[r#"
            docs/architecture.md: the architecture guide is missing: restore it, or give this check its new path
            docs/guide.md:20:16: a link to `gone.md`, but Git tracks no `docs/gone.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:20:46: a link to `other.md#gone`, but `docs/other.md` has no heading whose anchor is `gone`: link a heading by the anchor GitHub derives from its text, or remove the anchor
            docs/guide.md:20:70: a link to `#setup-2`, but `docs/guide.md` has no heading whose anchor is `setup-2`: link a heading by the anchor GitHub derives from its text, or remove the anchor
            docs/guide.md:21:7: a link to `../../outside.md`, which isn't a path from this document to a file of the repository: write one relative to this document
            docs/guide.md:21:40: a link to `/docs/other.md`, which isn't a path from this document to a file of the repository: write one relative to this document
            docs/guide.md:21:66: a link to `figures/gone.svg`, but Git tracks no `docs/figures/gone.svg`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:22:13: a link to `notes.md`, but Git tracks no `docs/notes.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:22:34: a link to `deleted.md`, but Git tracks no `docs/deleted.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:22:54: a link to `#Setup`, but `docs/guide.md` has no heading whose anchor is `Setup`: link a heading by the anchor GitHub derives from its text, or remove the anchor
            docs/guide.md:24:13: a link to `other.md#gone`, but `docs/other.md` has no heading whose anchor is `gone`: link a heading by the anchor GitHub derives from its text, or remove the anchor
            docs/guide.md:26:8: a link to `gone-ref.md`, but Git tracks no `docs/gone-ref.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:36:18: a link to `#fenced-heading`, but `docs/guide.md` has no heading whose anchor is `fenced-heading`: link a heading by the anchor GitHub derives from its text, or remove the anchor
            docs/guide.md:38:53: a link to `gone-after.md`, but Git tracks no `docs/gone-after.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:49:19: a link to `gone-item.md`, but Git tracks no `docs/gone-item.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:53:19: a link to `gone-between.md`, but Git tracks no `docs/gone-between.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/guide.md:57:39: a link to `gone%20file.md`, but Git tracks no `docs/gone file.md`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link"#]],
    );
}

#[test]
fn snapshot_blocks() {
    use Standing::Tracked;
    let block = |name: &str| {
        format!(
            "<!-- snapshot: {name} -->\n\n<!-- prettier-ignore -->\n```text\nout\n```\n\n\
             <!-- endsnapshot -->\n"
        )
    };
    let guide = format!(
        "# Guide\n\n{}\n{}\n````markdown\n{}````\n",
        block("claimed"),
        block("unclaimed"),
        block("shown")
    );
    let test = "#[test]\nfn shows() {\n    guide::assert_snapshot(\"docs/guide.md\", \"claimed\", \"out\");\n}\n";
    check(
        &[
            ("docs/guide.md", guide, Tracked),
            ("tests/it.rs", test.to_owned(), Tracked),
        ],
        tidy,
        &expect![[
            r#"docs/guide.md:12: no test asserts snapshot `unclaimed`, as no Rust file spells "unclaimed": pass that name to `guide::assert_snapshot` in the test whose output the block shows, or remove the block"#
        ]],
    );
}

#[test]
fn figures() {
    use Standing::Tracked;
    let figure =
        |title: &str, body: &str| format!("<svg>\n{title}<desc>A figure.</desc>\n{body}</svg>\n");
    let good = figure(
        "<title>A figure</title>",
        "<text class=\"code mid\">a-crate</text><text class=\"code\">a-bin</text>\n\
         <text class=\"note\">Words, not code. <tspan class=\"code\">run</tspan></text>\n\
         <text class=\"name code\">Run::prepare install-tools outcome.json</text>\n",
    );
    let bad = "<svg>\n<style>@font-face{}</style>\n<script>run()</script>\n\
               <image href=\"x.png\"/><text class=\"code\">Gone::prepare</text>\n</svg>\n"
        .to_owned();
    let map = "# Architecture\n\n![The machines.](figures/good.svg) beside\n\
               ![](figures/bad.svg), ![A chart.](chart.png) and\n\
               ![A gone one.](figures/gone.svg), with `#![no_std]` and `expect![[\"\"]]`.\n"
        .to_owned();
    let guide = "![Again.](../figures/good.svg) and ![Out.](../../../good.svg) and \
                 ![Far.](https://example.com/a.svg)\n\
                 <p align=\"center\"><img alt=\"A mark.\" width=\"160\" src=\"../figures/mark.svg\"></p> \
                 <img src=\"../figures/good.svg\"> <img src=\"../chart.png\" alt=\"A chart.\"> <imgs>\n"
        .to_owned();
    let code = "enum Command {\n    InstallTools,\n    #[expect(dead_code)]\n    Run(Run),\n}\n\
                struct Run;\nfn prepare() {}\nconst OUTCOME: &str = \"outcome.json\";\n"
        .to_owned();
    let manifest = "[package]\nname = \"a-crate\"\n\n[[bin]]\nname = \"a-bin\"\n".to_owned();
    check(
        &[
            ("docs/architecture.md", map, Tracked),
            ("docs/dev/guide.md", guide, Tracked),
            ("docs/figures/good.svg", good, Tracked),
            ("docs/figures/bad.svg", bad, Tracked),
            (
                "docs/figures/mark.svg",
                figure("<title>A mark</title>", ""),
                Tracked,
            ),
            (
                "docs/figures/orphan.svg",
                figure("<title id=\"t\">An orphan</title>", ""),
                Tracked,
            ),
            ("docs/figures/chart.png", "PNG\n".to_owned(), Tracked),
            ("Cargo.toml", manifest, Tracked),
            ("src/lib.rs", code, Tracked),
        ],
        tidy,
        &expect![[r#"
            docs/architecture.md:4:35: a link to `chart.png`, but Git tracks no `docs/chart.png`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/architecture.md:5:16: a link to `figures/gone.svg`, but Git tracks no `docs/figures/gone.svg`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/dev/guide.md:1:44: a link to `../../../good.svg`, which isn't a path from this document to a file of the repository: write one relative to this document
            docs/dev/guide.md:2:123: a link to `../chart.png`, but Git tracks no `docs/chart.png`: correct the path, which is relative to this document, stage a new file with `git add`, or remove the link
            docs/architecture.md:4:1: an image of `figures/bad.svg` has no alt text: say in it what the figure shows, for a reader who can't see it
            docs/architecture.md:4:23: an image of `chart.png`, which isn't an SVG in `docs/figures/`: draw it as one there, and embed that
            docs/dev/guide.md:1:36: an image of `../../../good.svg`, which isn't an SVG in `docs/figures/`: draw it as one there, and embed that
            docs/dev/guide.md:1:67: an image of `https://example.com/a.svg`, which isn't an SVG in `docs/figures/`: draw it as one there, and embed that
            docs/dev/guide.md:2:81: an image of `../figures/good.svg` has no alt text: say in it what the figure shows, for a reader who can't see it
            docs/dev/guide.md:2:113: an image of `../chart.png`, which isn't an SVG in `docs/figures/`: draw it as one there, and embed that
            docs/figures/bad.svg: the figure has no `<title>`: add one that names what it shows, which a screen reader reads
            docs/figures/bad.svg: the figure has no `<desc>`: add one that says it in prose, which a screen reader reads
            docs/figures/bad.svg:2: the figure holds `@font-face`: remove it, as a figure is text and shapes alone, in the system's fonts
            docs/figures/bad.svg:3: the figure holds `<script`: remove it, as a figure is text and shapes alone, in the system's fonts
            docs/figures/bad.svg:4: the figure holds `<image`: remove it, as a figure is text and shapes alone, in the system's fonts
            docs/figures/bad.svg:4: the figure sets `Gone` as code, but nothing in the workspace is named so: name it as the code does now, or set it as prose
            docs/figures/chart.png: a file in `docs/figures/` that isn't an SVG: draw it as one, whose text stays text
            docs/figures/orphan.svg: no document embeds the figure: embed it beside the prose that states what it shows, or remove it"#]],
    );
}

#[test]
fn links() {
    use Standing::Tracked;
    // Each link is made here, so that tidy doesn't find it in this file.
    let at = |rest: &str| format!("https://github.com/o/r/{rest}");
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let code = [
        format!("// {}\n", at(&format!("blob/{sha}/src/a.rs#L1-L2"))),
        format!("// {}\n", at("blob/main/src/a.rs")),
        format!("// <{}>, a directory at a tag\n", at("tree/v1.0/src")),
        format!("// ({}), at a short SHA\n", at("blob/0123456/a.zig")),
        format!("// {}, a document\n", at("blob/main/docs/a.md#part")),
        format!("// {}, {}, {}\n", at(""), at("tree/main"), at("tree/main/")),
        format!("// {}\n", at("releases/download/v1/a.tgz")),
        format!("const S: &str = \"{}\";\n", at("blob/main/a.rs")),
    ];
    let text = |line: String| line + "\n";
    check(
        &[
            ("a.rs", code.concat(), Tracked),
            (
                "b.md",
                text(format!("[B]({})", at("blob/master/b.py"))),
                Tracked,
            ),
            (
                "c.toml",
                text(format!("# {}", at("blob/HEAD/c.rs"))),
                Tracked,
            ),
            ("d.txt", text(at("blob/main/d.rs")), Tracked),
            (
                "crates/lang/tests/conformance/suite/e.star",
                text(format!("# {}", at("blob/main/e.star"))),
                Tracked,
            ),
        ],
        tidy,
        &expect![[r#"
            a.rs:2:4: a link to code at `main`, which can move: link it at the full SHA of the commit that was read
            a.rs:3:5: a link to code at `v1.0`, which can move: link it at the full SHA of the commit that was read
            a.rs:4:5: a link to code at `0123456`, which can move: link it at the full SHA of the commit that was read
            a.rs:8:18: a link to code at `main`, which can move: link it at the full SHA of the commit that was read
            b.md:1:5: a link to code at `master`, which can move: link it at the full SHA of the commit that was read
            c.toml:1:3: a link to code at `HEAD`, which can move: link it at the full SHA of the commit that was read"#]],
    );
}

#[test]
fn retired_words() {
    use Standing::{Ignored, Tracked, Untracked};
    use tidy::retired::Retired;
    let rules = [
        Retired {
            word: "gizmo",
            replacement: "widget",
            exceptions: &["vendor/", "docs/theirs.md"],
        },
        Retired {
            word: "doohickey",
            replacement: "gadget",
            exceptions: &["docs/gone.md"],
        },
    ];
    let code = "// A Gizmo, two gizmos.\n\
                fn gizmo_count() {}\n\
                struct GizmoSet;\n\
                const S: &str = \"no gizmo\";\n\
                // https://example.com/gizmo/a and gizmology, a word of its own.\n";
    let file = |path, text: &str, standing| (path, text.to_owned(), standing);
    check(
        &[
            file("xtask/src/tidy/retired_words.rs", "// A gizmo.\n", Tracked),
            file("src/lib.rs", code, Tracked),
            file(
                "docs/guide.md",
                "Each [gizmo](https://example.com/gizmo).\n",
                Tracked,
            ),
            file("docs/theirs.md", "Their gizmo.\n", Tracked),
            file("docs/notes.md", "A gizmo.\n", Untracked),
            file("vendor/lib.rs", "// A gizmo.\n", Tracked),
            file("ignored/lib.rs", "// A gizmo.\n", Ignored),
            file("Cargo.toml", "# A gizmo.\n", Tracked),
        ],
        |repo| {
            crate::tidy_repository::check(repo, &[], &rules, &[])
                .unwrap_err()
                .to_string()
        },
        &expect![[r#"
            docs/guide.md:1:7: `gizmo` holds the retired word `gizmo`: write `widget`, as docs/glossary.md does, or list the file as an exception in xtask/src/tidy/retired_words.rs where the word is another project's
            src/lib.rs:1:6: `Gizmo` holds the retired word `gizmo`: write `widget`, as docs/glossary.md does, or list the file as an exception in xtask/src/tidy/retired_words.rs where the word is another project's
            src/lib.rs:1:17: `gizmos` holds the retired word `gizmo`: write `widget`, as docs/glossary.md does, or list the file as an exception in xtask/src/tidy/retired_words.rs where the word is another project's
            src/lib.rs:2:4: `gizmo_count` holds the retired word `gizmo`: write `widget`, as docs/glossary.md does, or list the file as an exception in xtask/src/tidy/retired_words.rs where the word is another project's
            src/lib.rs:3:8: `GizmoSet` holds the retired word `gizmo`: write `widget`, as docs/glossary.md does, or list the file as an exception in xtask/src/tidy/retired_words.rs where the word is another project's
            src/lib.rs:4:21: `gizmo` holds the retired word `gizmo`: write `widget`, as docs/glossary.md does, or list the file as an exception in xtask/src/tidy/retired_words.rs where the word is another project's
            xtask/src/tidy/retired_words.rs: `docs/gone.md`, an exception for `doohickey`, holds no such word: take it off the list"#]],
    );
}

#[test]
fn test_binaries() {
    use Standing::Tracked;
    let file = |path, text: &str| (path, text.to_owned(), Tracked);
    let package = |name: &str| format!("[package]\nname = \"{name}\"\n");
    check(
        &[
            file("Cargo.toml", "[workspace]\n"),
            file("held/Cargo.toml", &package("held")),
            file("held/tests/it/main.rs", ""),
            file("held/tests/it/part.rs", ""),
            file("held/tests/it/part/main.rs", ""),
            file("held/inner/Cargo.toml", &package("inner")),
            file("held/inner/tests/it.rs", ""),
            file("loose/Cargo.toml", &package("loose")),
            file("loose/tests/a.rs", ""),
            file("loose/tests/b/main.rs", ""),
        ],
        tidy,
        &expect![
            "loose/Cargo.toml: the package has 2 integration test binaries, `tests/a.rs`, `tests/b/main.rs`: make each a module of one, as each links the package and its dependencies again"
        ],
    );
}

#[test]
fn test_data() {
    use Standing::{Deleted, Ignored, Tracked, Untracked};
    let file = |path| (path, "data\n".to_owned(), Tracked);
    check(
        &[
            (
                "crates/a/tests/it/main.rs",
                "fn main() {}\n".to_owned(),
                Tracked,
            ),
            file("crates/a/tests/it/records/outcome.json"),
            file("crates/a/tests/fixtures/README.md"),
            ("crates/a/tests/new.txt", "data\n".to_owned(), Untracked),
            (
                "crates/a/tests/ignored/kept.json",
                "data\n".to_owned(),
                Ignored,
            ),
            ("crates/a/tests/gone.json", "data\n".to_owned(), Deleted),
            file("crates/a/src/tests.json"),
            file("crates/a/tests.json"),
            file("crates/lang/tests/conformance/suite/LICENSE"),
            file("crates/lang/tests/conformance/suite/list.star"),
            file("crates/lang/tests/fixtures/lib/parts.star"),
            file("crates/lang/tests/fixtures/lib/parts.json"),
            file("crates/pumpkin/tests/it/help/run.svg"),
            file("crates/pumpkin/tests/it/help/run.txt"),
            file("crates/pumpkin/tests/it/ls/styled.svg"),
            file("crates/pumpkin/tests/it/records/run.svg"),
        ],
        tidy,
        &expect![[r#"
            crates/a/tests/new.txt: a file that isn't Rust, under a `tests/` directory: make what the test reads in the test, with Pumpkin's own writer where Pumpkin reads it
            crates/a/tests/fixtures/README.md: a file that isn't Rust, under a `tests/` directory: make what the test reads in the test, with Pumpkin's own writer where Pumpkin reads it
            crates/a/tests/it/records/outcome.json: a file that isn't Rust, under a `tests/` directory: make what the test reads in the test, with Pumpkin's own writer where Pumpkin reads it
            crates/lang/tests/fixtures/lib/parts.json: a file that isn't Rust, under a `tests/` directory: make what the test reads in the test, with Pumpkin's own writer where Pumpkin reads it
            crates/pumpkin/tests/it/help/run.txt: a file that isn't Rust, under a `tests/` directory: make what the test reads in the test, with Pumpkin's own writer where Pumpkin reads it
            crates/pumpkin/tests/it/records/run.svg: a file that isn't Rust, under a `tests/` directory: make what the test reads in the test, with Pumpkin's own writer where Pumpkin reads it"#]],
    );
}

#[test]
fn ceilings() {
    use Standing::Tracked;
    let rust = |count| lines("fn f() {}", count);
    let ceilings = [
        ("src/grown.rs", 1001),
        ("src/held.rs", 1001),
        ("src/shrunk.rs", 1002),
        ("src/split.rs", 1001),
        ("src/below.rs", 999),
        ("src/gone.rs", 1001),
        ("src/held.rs", 1001),
    ];
    check(
        &[
            ("src/at_cap.rs", rust(1000), Tracked),
            ("src/below.rs", rust(1000), Tracked),
            ("src/long.rs", rust(1001), Tracked),
            ("src/page/long.js", lines("f();", 1001), Tracked),
            ("crates/a/tests/it/long.rs", rust(1001), Tracked),
            ("docs/lines.md", lines("Line.", 1001), Tracked),
            ("src/grown.rs", rust(1002), Tracked),
            ("src/held.rs", rust(1001), Tracked),
            ("src/shrunk.rs", rust(1001), Tracked),
            ("src/split.rs", rust(1000), Tracked),
        ],
        |repo| tidy_with_ceilings(repo, &ceilings),
        &expect![[r#"
            xtask/tests/it/tidy_repository/ceilings.rs: duplicate source file ceiling for `src/held.rs`: keep one entry
            src/below.rs: the file has 1000 lines, within the cap of 1000: take it off xtask/tests/it/tidy_repository/ceilings.rs
            src/grown.rs: the file has 1002 lines, over the cap of 1000 and its ceiling of 1001 in xtask/tests/it/tidy_repository/ceilings.rs, which only goes down: put what is new in a module of its own, or split the file into modules that each hold one thing, in a pull request that only moves code
            src/long.rs: the file has 1001 lines, over the cap of 1000: put what is new in a module of its own, or split the file into modules that each hold one thing, in a pull request that only moves code
            src/page/long.js: the file has 1001 lines, over the cap of 1000: put what is new in a module of its own, or split the file into modules that each hold one thing, in a pull request that only moves code
            src/shrunk.rs: the file has 1001 lines, under its ceiling of 1002 in xtask/tests/it/tidy_repository/ceilings.rs: lower the ceiling to 1001
            src/split.rs: the file has 1000 lines, within the cap of 1000: take it off xtask/tests/it/tidy_repository/ceilings.rs
            xtask/tests/it/tidy_repository/ceilings.rs: `src/gone.rs` isn't a source file of the repository: take it off the list"#]],
    );
}

#[test]
fn markdown_paths() {
    use std::os::unix::fs::symlink;

    use Standing::Tracked;
    check(
        &[
            ("doc.md", String::new(), Tracked),
            ("linked/other.md", String::new(), Tracked),
            ("replaced.md", String::new(), Tracked),
        ],
        |repo| {
            fs::rename(repo.root.join("linked"), repo.root.join("target")).unwrap();
            symlink("target", repo.root.join("linked")).unwrap();
            fs::remove_file(repo.root.join("replaced.md")).unwrap();
            write(repo.root, "replaced.md/untracked.md", "");
            tidy::document_paths(repo).unwrap().join("\n")
        },
        &expect![[r#"
            doc.md
            docs/architecture.md"#]],
    );
}

#[test]
fn prose() {
    let scratch = TestDir::new();
    let root = scratch.path();
    let paths = ["draft.md", "notes.md"].map(|name| root.join(name));
    let rule = &tidy::retired::RULES[0];
    write(root, "draft.md", &format!("A {}.\n", rule.word));
    // Split the URL so the repository's link check can scan this test.
    write(
        root,
        "notes.md",
        concat!("[A](https://github.com/o/r/", "blob/main/a.rs).\n"),
    );
    let error = tidy::prose::check(&paths).unwrap_err().to_string();
    assert!(
        error.contains(&format!(
            "draft.md:1:3: `{0}` holds the retired word `{0}`",
            rule.word
        )),
        "{error}"
    );
    assert!(
        error.contains("notes.md:1:5: a link to code at `main`"),
        "{error}"
    );

    write(root, "draft.md", "One idea. Another.\n");
    tidy::prose::check(&paths[..1]).unwrap();
}

#[test]
fn page_text() {
    use Standing::Tracked;
    let page = "crates/view/src/page/";
    let setter = "node.textContent = shown(text);\n".to_owned();
    let script = "node.textContent = said;\nnode.title += \"more\";\nnode.innerHTML=said;\n\
                  if (node.textContent === said) g.fillText(said, 0, 0);\n\
                  // node.textContent = said;\nnode.titled = said;\nstate.data = said;\n\
                  node.ariaLabel = said;\nnode.setAttribute(\"title\", said);\n\
                  node.setAttribute(\"class\", said);\n"
        .to_owned();
    check(
        &[
            (&format!("{page}h.js"), setter, Tracked),
            (&format!("{page}list.js"), script.clone(), Tracked),
            (&format!("{page}scheme.js"), script.clone(), Tracked),
            ("elsewhere/list.js", script, Tracked),
        ],
        tidy,
        &expect![[r#"
            crates/view/src/page/list.js:1: `.textContent =` sets text, which would show a record's control characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` or `label`, which show them escaped
            crates/view/src/page/list.js:2: `.title =` sets text, which would show a record's control characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` or `label`, which show them escaped
            crates/view/src/page/list.js:3: `.innerHTML =` sets text, which would show a record's control characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` or `label`, which show them escaped
            crates/view/src/page/list.js:4: `fillText(` sets text, which would show a record's control characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` or `label`, which show them escaped
            crates/view/src/page/list.js:8: `.ariaLabel =` sets text, which would show a record's control characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` or `label`, which show them escaped
            crates/view/src/page/list.js:9: `setAttribute("title"` sets text, which would show a record's control characters as they are: set it with `h.js`'s `h`, `fill`, `set`, `setText` or `label`, which show them escaped"#]],
    );
}
