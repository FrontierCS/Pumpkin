use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize as _, Deserializer};
use stdx::Context as _;
use toml::de::DeTable;

use super::Tables;

enum Step {
    Key(String),
    Index(usize),
    Variant,
}

pub fn parse(path: &Path, text: &str) -> Result<Tables, String> {
    let shown = |mut error: toml::de::Error| {
        error.set_input(Some(text));
        error.to_string().trim_end().to_owned()
    };
    let document = DeTable::parse(text)
        .map_err(shown)
        .context(path.display())?;
    let wrong = |error: String| {
        let mut others = document.clone();
        let controllers = others.get_mut().remove("controllers").is_some();
        let others = tables(toml::Deserializer::from(others));
        let given = if controllers && others.is_ok_and(|(_, unknown)| unknown.is_empty()) {
            "\na controller's admin gives its `[controllers.<name>]` table"
        } else {
            ""
        };
        format!("{}: {error}{given}", path.display())
    };
    let (tables, unknown) =
        tables(toml::Deserializer::from(document.clone())).map_err(|error| wrong(shown(error)))?;
    if unknown.is_empty() {
        return Ok(tables);
    }
    let keys = toml::Table::deserialize(toml::Deserializer::from(document.clone()))
        .map_err(|error| wrong(shown(error)))?;
    Err(wrong(unknown_keys(keys, &unknown)))
}

fn unknown_keys(tables: toml::Table, unknown: &[Vec<Step>]) -> String {
    let names = removed(&mut toml::Value::Table(tables), unknown);
    let them = if names.len() == 1 { "it" } else { "them" };
    format!(
        "no table of a configuration takes {}: remove {them}, as {} says what each table \
         takes",
        names.join(", "),
        super::reference()
    )
}

pub fn remove_unknown(tables: &mut toml::Table) -> Result<Vec<String>, String> {
    let shown = |error: toml::de::Error| error.to_string().trim_end().replace('\n', " ");
    let (_, unknown) = self::tables(tables.clone()).map_err(shown)?;
    let mut document = toml::Value::Table(std::mem::take(tables));
    let names = removed(&mut document, &unknown);
    let toml::Value::Table(document) = document else {
        unreachable!("`removed` keeps the top of the document a table")
    };
    *tables = document;
    Ok(names)
}

fn tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<(Tables, Vec<Vec<Step>>), D::Error> {
    let mut unknown = Vec::new();
    let tables = serde_ignored::deserialize(deserializer, |path| {
        let mut steps = Vec::new();
        let mut at = &path;
        loop {
            at = match at {
                serde_ignored::Path::Root => break,
                serde_ignored::Path::Map { parent, key } => {
                    steps.push(Step::Key(key.clone()));
                    parent
                }
                serde_ignored::Path::Seq { parent, index } => {
                    steps.push(Step::Index(*index));
                    parent
                }
                serde_ignored::Path::NewtypeVariant { parent } => {
                    steps.push(Step::Variant);
                    parent
                }
                serde_ignored::Path::Some { parent }
                | serde_ignored::Path::NewtypeStruct { parent } => parent,
            };
        }
        steps.reverse();
        unknown.push(steps);
    })?;
    Ok((tables, unknown))
}

fn removed(document: &mut toml::Value, unknown: &[Vec<Step>]) -> Vec<String> {
    let mut names = Vec::new();
    for steps in unknown {
        let mut name = String::new();
        let dotted = |name: &mut String, key: &str| {
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(key);
        };
        let Some((Step::Key(last), steps)) = steps.split_last() else {
            unreachable!("serde_ignored names only a table's entry as ignored, by its key")
        };
        let mut value = &mut *document;
        for step in steps {
            let next = match (step, value) {
                (Step::Key(key), toml::Value::Table(table)) => {
                    dotted(&mut name, key);
                    table.get_mut(key)
                }
                (Step::Variant, toml::Value::Table(table)) => {
                    table.iter_mut().next().map(|(key, value)| {
                        dotted(&mut name, key);
                        value
                    })
                }
                (Step::Index(index), toml::Value::Array(array)) => {
                    let _ = write!(name, "[{index}]");
                    array.get_mut(*index)
                }
                _ => None,
            };
            value = next.unwrap_or_else(|| {
                unreachable!("each step that serde_ignored took is in the document it read")
            });
        }
        let toml::Value::Table(table) = value else {
            unreachable!("serde_ignored names only a table's entry as ignored")
        };
        table.remove(last);
        dotted(&mut name, last);
        names.push(format!("`{name}`"));
    }
    names
}
