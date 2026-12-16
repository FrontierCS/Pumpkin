//! Mutate a task that has already passed checking. Keep the diagnostic with
//! its edit so a different failure cannot satisfy the probe.

use std::fmt::Write as _;

use lang::Label;
use runtime::task;
use serde::Serialize;

use super::{Batch, Example, Offer, load};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Error {
    DuplicateArgument,
    UnknownArgument,
    Integer,
    Boolean,
    PrivateLoad,
    LoadCycle,
    MissingFile,
    Syntax,
    UnknownName,
    Recursion,
    Overflow,
    Bytes,
    Steps,
    Nesting,
    Calls,
    Recipe,
    Body,
    Nonfinite,
    KeywordType,
    CallerType,
    Memory,
    Payload,
    RoleName,
    Placement,
    Capacity,
}

enum Expected {
    Duplicate,
    Task(&'static str),
    Placement,
    Capacity,
}

impl Error {
    pub(super) fn draw(seed: u64) -> Option<Self> {
        let errors = [
            Self::DuplicateArgument,
            Self::UnknownArgument,
            Self::Integer,
            Self::Boolean,
            Self::PrivateLoad,
            Self::LoadCycle,
            Self::MissingFile,
            Self::Syntax,
            Self::UnknownName,
            Self::Recursion,
            Self::Overflow,
            Self::Bytes,
            Self::Nesting,
            Self::Calls,
            Self::Recipe,
            Self::Body,
            Self::Nonfinite,
            Self::KeywordType,
            Self::CallerType,
            Self::Memory,
            Self::Payload,
            Self::RoleName,
            Self::Placement,
            Self::Capacity,
        ];
        // Keep million-expression runs sparse in debug builds.
        if seed % 256 == 33 {
            return Some(Self::Steps);
        }
        let index = usize::try_from(seed % 32).unwrap();
        (!index.is_multiple_of(4)).then(|| errors[index - index / 4 - 1])
    }

    pub(super) fn boundary(self, example: &mut Example) {
        let options = example.file("//options.star");
        match self {
            Self::Nesting => {
                writeln!(options, "X = {}1{}", "[".repeat(128), "]".repeat(128)).unwrap();
            }
            Self::Calls => {
                writeln!(options, "def f0():\n    return 1").unwrap();
                for n in 1..48 {
                    writeln!(options, "def f{n}():\n    return f{}()", n - 1).unwrap();
                }
                writeln!(options, "X = f47()").unwrap();
            }
            _ => {}
        }
    }

    pub(super) fn check(self, mut example: Example, batch: &mut Batch) {
        let expected = self.damage(&mut example);
        if let Expected::Duplicate = expected {
            let errors = example.args(Some("edge=1")).unwrap_err();
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("given already"), "{self:?}: {errors:?}");
            batch.record("argument-error", errors);
            return;
        }
        batch.record("language-mutation", (self, &example.files.0, &example.args));
        let args = example.args(None).unwrap();
        let task = load(example.files, &example.entry, &args);
        if let Expected::Task(why) = expected {
            let problems = task.err().unwrap();
            let message = problems.to_string();
            assert_eq!(problems.count(), 1, "{self:?}: {message}");
            assert!(
                message.lines().next().unwrap().contains(why),
                "{self:?}: {message}"
            );
            batch.record("task-error", message);
            return;
        }
        let placement = task.unwrap().place(Offer::local(), Offer::view);
        let refusal = if let Expected::Placement = expected {
            let errors = placement.err().unwrap().errors;
            assert_eq!(errors.as_slice()[0].at.ir.as_str(), "/roles/0/needs");
            assert_eq!(errors.as_slice()[0].why, ["`sim/container`: 24 CPUs"]);
            errors
        } else {
            let (placed, selected) = placement.unwrap();
            let errors =
                task::capacity(&placed.workflow, &selected, Vec::new(), Offer::fits).unwrap_err();
            assert!(
                errors.as_slice()[0].message.contains("more whole cores"),
                "{errors}"
            );
            errors
        };
        assert_eq!(refusal.as_slice().len(), 1);
        batch.record("placement-error", refusal.to_string());
    }

    fn damage(self, task: &mut Example) -> Expected {
        let why = match self {
            Self::DuplicateArgument => return Expected::Duplicate,
            Self::UnknownArgument => task.arg("unused", "1", "declared by no"),
            Self::Integer => task.arg("edge", "9223372036854775808", "decimal digits"),
            Self::Boolean => task.arg("flip", "True", "no bool"),
            Self::PrivateLoad => {
                task.prepend("load(\"//private.star\", \"_secret\")", "is private")
            }
            Self::LoadCycle => {
                task.prepend("load(\"//series.star\", \"series\")", "loading already")
            }
            Self::MissingFile => {
                task.files
                    .0
                    .remove(&Label::parse("//options.star").unwrap());
                "no source for"
            }
            Self::Syntax => task.append(
                "def loop():\n    for v in []:\n        pass",
                "a `for` statement",
            ),
            Self::UnknownName => task.append("def unused():\n    return absent", "is not defined"),
            Self::Recursion => {
                task.append("def f():\n    return f()\nX = f()", "never calls itself")
            }
            Self::Overflow => task.append("X = 9223372036854775807 + 1", "overflows 64 bits"),
            Self::Bytes => task.append(EXPAND, "more than 268435456 bytes"),
            Self::Steps => task.append(STEPS, "runs past 1000000 steps"),
            Self::Nesting => {
                writeln!(
                    task.file("//options.star"),
                    "Y = {}0{}",
                    "[".repeat(129),
                    "]".repeat(129)
                )
                .unwrap();
                "nests 129 deep"
            }
            Self::Calls => task.append(
                "def f48():\n    return f47()\nY = f48()",
                "49 functions at once",
            ),
            Self::CallerType => {
                edit(task.file("//calls.star"), "edge: int", "edge");
                "its caller gives it"
            }
            Self::Recipe => task.edit(
                "mount = ",
                "target = \"missing\", mount = ",
                "names no stage",
            ),
            Self::Body => task.edit(r#""body": probe"#, BODY, "give `body` a function"),
            Self::Nonfinite => task.edit(TABLE, NONFINITE, "a finite float"),
            Self::KeywordType => {
                task.edit(TABLE, TYPED, "keyword `table` can't be `True`: give an int")
            }
            Self::Memory => task.edit("1 * MiB", "MiB + 1", "whole number of MiB"),
            Self::Payload => task.edit("64 * MiB", "64 * MiB + 1", "over the op payload limit"),
            Self::RoleName => task.edit("AGENT = ", LONG_NAME, "1 to 64 characters"),
            Self::Placement | Self::Capacity => {
                let file = task.files.0.get_mut(&task.entry).unwrap();
                if self == Self::Placement {
                    edit(file, "23000", "24001");
                    return Expected::Placement;
                }
                edit(file, "23000", "23001");
                return Expected::Capacity;
            }
        };
        Expected::Task(why)
    }
}

const LONG_NAME: &str =
    r#"AGENT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" + "#;
const TABLE: &str = r#""table": TABLE"#;
const BODY: &str = r#""body": {"file": "//calls.star", "def": "compute"}"#;
const NONFINITE: &str = r#""table": {"rows": [float("inf")]}"#;
const TYPED: &str = r#""table": {"rows": [True]}"#;
const EXPAND: &str = r#"a = "aaaaaaaaaaaaaaaa"
b = a.replace("a", a)
c = b.replace("a", b)
d = c.replace("a", c)"#;
const STEPS: &str = r#"a = "aaaaaaaaaa"
b = a.replace("a", a).replace("a", a).split("a")
x = [i for i in b for j in b if False]"#;

impl Example {
    fn file(&mut self, path: &str) -> &mut String {
        self.files.0.get_mut(&Label::parse(path).unwrap()).unwrap()
    }

    fn arg(&mut self, key: &'static str, value: &str, why: &'static str) -> &'static str {
        self.args.insert(key, value.into());
        why
    }

    fn append(&mut self, code: &str, why: &'static str) -> &'static str {
        writeln!(self.file("//options.star"), "{code}").unwrap();
        why
    }

    fn prepend(&mut self, code: &str, why: &'static str) -> &'static str {
        self.file("//options.star")
            .insert_str(0, &format!("{code}\n"));
        why
    }

    fn edit(&mut self, old: &str, new: &str, why: &'static str) -> &'static str {
        edit(self.files.0.get_mut(&self.entry).unwrap(), old, new);
        why
    }
}

fn edit(file: &mut String, old: &str, new: &str) {
    assert_eq!(file.matches(old).count(), 1, "{old}");
    *file = file.replace(old, new);
}
