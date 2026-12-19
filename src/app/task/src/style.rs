use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;
use std::{fs, io};

use embedded::Embedded;
use lang::Finding;
use serde::Deserialize;
use stdx::process::{Bound, Echo, Environment, Failure, Run};

const ALWAYS: [&str; 2] = ["--config=off", "--type=default"];

// The formatter answers at once, so this bound ends only one that hangs. It is TigerBeetle's
// default for each command that its scripts run:
// https://github.com/tigerbeetle/tigerbeetle/blob/3cd7cf4799f65c81ffbc36eda788b8b26fd7da72/src/shell.zig#L462-L469
const FORMAT_TIMEOUT: Duration = Duration::from_mins(10);

const LINTS: [(&str, &str); 20] = [
    (
        "load",
        "this name is loaded, but never used: drop it from the `load`",
    ),
    (
        "unused-variable",
        "this is bound, but never used: use it, or drop it",
    ),
    (
        "no-effect",
        "this expression's value is never used: use it, or drop the statement",
    ),
    (
        "uninitialized",
        "this name may be unbound here, as a path to this use doesn't bind it: bind it on every \
         path to this use",
    ),
    (
        "unreachable",
        "this statement is never reached, as one before it ends its block: drop it, or move it \
         before that one",
    ),
    (
        "return-value",
        "this function returns a value on some paths, but not on others: return one on every \
         path, or on none",
    ),
    (
        "module-docstring",
        "the file has no docstring: begin it with a string that says what it holds",
    ),
    (
        "function-docstring",
        "this function has no docstring: begin its body with a string that says what it does",
    ),
    (
        "function-docstring-header",
        "this docstring doesn't begin with a summary of one line: write one, then a blank line",
    ),
    (
        "function-docstring-args",
        "this docstring's `Args:` doesn't name the function's parameters: give each a line, and \
         no other name",
    ),
    (
        "function-docstring-return",
        "this docstring doesn't say what the function returns: say it under `Returns:`",
    ),
    (
        "name-conventions",
        "this name breaks the naming convention: name a variable in lower_snake_case, and a \
         constant in UPPER_SNAKE_CASE",
    ),
    (
        "confusing-name",
        "this name reads as another character: name it other than `l`, `I` or `O`",
    ),
    (
        "skylark-comment",
        "this comment names the language by its old name: say \"Starlark\"",
    ),
    (
        "skylark-docstring",
        "this docstring names the language by its old name: say \"Starlark\"",
    ),
    (
        "string-iteration",
        "this iterates over a string, which Starlark refuses: iterate over its indices, or over \
         a list",
    ),
    (
        "dict-concatenation",
        "this adds dicts with `+`, which Starlark refuses: make one dict, as a comprehension does",
    ),
    (
        "dict-method-named-arg",
        "this passes `default` to a dict's method by name, which it takes by position alone: pass \
         it by position",
    ),
    (
        "integer-division",
        "this divides an int by an int with `/`, which gives a float: use `//` for an int, or \
         divide by a float",
    ),
    (
        "keyword-positional-params",
        "this passes by name a parameter that is positional: pass it by position",
    ),
];

#[derive(Deserialize)]
struct Report {
    files: Vec<Linted>,
}

#[derive(Deserialize)]
struct Linted {
    valid: bool,
    warnings: Vec<Warning>,
}

#[derive(Deserialize)]
struct Warning {
    category: String,
    start: Position,
    end: Position,
}

#[derive(Deserialize)]
struct Position {
    line: usize,
    column: usize,
}

impl Position {
    fn offset(&self, text: &str) -> Option<usize> {
        let start = match self.line.checked_sub(1)? {
            0 => 0,
            before => text.match_indices('\n').nth(before - 1)?.0 + 1,
        };
        let line = &text[start..];
        let line = line.find('\n').map_or(line, |end| &line[..end]);
        let mut columns = line.char_indices().map(|(at, _)| at).chain([line.len()]);
        Some(start + columns.nth(self.column.checked_sub(1)?)?)
    }
}

pub struct Formatter(PathBuf);

impl Formatter {
    pub fn embedded() -> Result<Self, String> {
        embedded::path(Embedded::Buildifier).map(Self)
    }

    fn format(&self, text: &str) -> Result<Result<String, Option<(usize, usize)>>, String> {
        match self.run(&["--mode=fix"], text) {
            Ok(output) => String::from_utf8(output.stdout)
                .map(Ok)
                .map_err(|_| "the formatter wrote a text that isn't UTF-8".to_owned()),
            Err(Failure::Exited { output, .. }) if output.status.code() == Some(1) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let place = stderr.strip_prefix("<stdin>:").and_then(|rest| {
                    let mut numbers = rest.splitn(3, ':').map(str::parse::<usize>);
                    Some((numbers.next()?.ok()?, numbers.next()?.ok()?))
                });
                Ok(Err(place))
            }
            Err(failure) => Err(failure.to_string()),
        }
    }

    pub(crate) fn lint(&self, text: &str) -> Result<Vec<Finding>, String> {
        let args = ["--mode=check", "--lint=warn", "--format=json"];
        let output = self
            .run(&args, text)
            .map_err(|failure| failure.to_string())?;
        let report: Report = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("the formatter's report isn't what is expected: {error}"))?;
        let Report { files } = report;
        let [Linted { valid, warnings }] = <[Linted; 1]>::try_from(files)
            .map_err(|files| format!("the formatter reported {} files, not 1", files.len()))?;
        if !valid {
            return Err(
                "the formatter doesn't read the file as Starlark, as `pumpkin` does".into(),
            );
        }
        let mut findings = Vec::new();
        for Warning {
            category,
            start,
            end,
        } in warnings
        {
            let Some((_, message)) = LINTS.iter().find(|(name, _)| *name == category) else {
                return Err(format!(
                    "the formatter reported the lint `{category}`, which no file that `pumpkin` \
                     evaluates can have: expected one of the lints that `pumpkin` says"
                ));
            };
            let (Some(from), Some(to)) = (start.offset(text), end.offset(text)) else {
                return Err(format!(
                    "the formatter reported `{category}` at {}:{}, which the file doesn't have",
                    start.line, start.column
                ));
            };
            let span = from..to.max(from);
            findings.push(Finding {
                span,
                message: (*message).to_owned(),
            });
        }
        findings.sort_by_key(|finding| (finding.span.start, finding.span.end));
        Ok(findings)
    }

    fn run(&self, args: &[&str], text: &str) -> Result<Output, Failure> {
        let mut command = stdx::process::command(&self.0, Environment::Only(&[]));
        command.args(ALWAYS).args(args);
        let how = Run::new(Bound::Within(FORMAT_TIMEOUT), Echo::Silent).input(text.as_bytes());
        stdx::process::run(&mut command, how)
    }
}

pub fn formatted(formatter: &Formatter, file: &Path, check: bool) -> Result<bool, String> {
    let shown = file.display();
    let text =
        fs::read(file).map_err(|error| format!("{shown}: the file can't be read: {error}"))?;
    let text = String::from_utf8(text)
        .map_err(|_| format!("{shown}: the file isn't UTF-8, as Starlark is: write it in UTF-8"))?;
    let rewritten = match formatter.format(&text)? {
        Ok(rewritten) => rewritten,
        Err(place) => {
            let (place, here) = match place {
                Some((line, column)) => (format!(":{line}:{column}"), " here"),
                None => (String::new(), ""),
            };
            return Err(format!(
                "{shown}{place}: the file isn't valid Starlark{here}, so it can't be formatted: \
                 make it valid Starlark"
            ));
        }
    };
    if rewritten == text {
        return Ok(true);
    }
    if !check {
        fs::write(file, rewritten)
            .map_err(|error| format!("{shown}: the file can't be written: {error}"))?;
    }
    Ok(false)
}

pub fn star_files(path: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let shown = path.display();
    let metadata = fs::metadata(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => {
            format!("{shown} doesn't exist: name a `.star` file, or a directory, that does")
        }
        _ => format!("{shown} can't be looked up: {error}"),
    })?;
    if metadata.is_dir() {
        return below(path, files);
    }
    if !(metadata.is_file() && is_star(path)) {
        return Err(format!(
            "{shown} is neither a `.star` file nor a directory: name one"
        ));
    }
    files.push(path.to_owned());
    Ok(())
}

fn below(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let read = |error| format!("{} can't be read: {error}", dir.display());
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(read)? {
        let entry = entry.map_err(read)?;
        let kind = entry.file_type().map_err(read)?;
        entries.push((entry.file_name(), kind));
    }
    entries.sort_by(|(one, _), (other, _)| one.cmp(other));
    for (name, kind) in entries {
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = dir.join(name);
        if kind.is_dir() {
            below(&path, files)?;
        } else if kind.is_file() && is_star(&path) {
            files.push(path);
        }
    }
    Ok(())
}

fn is_star(path: &Path) -> bool {
    path.extension() == Some("star".as_ref())
}
